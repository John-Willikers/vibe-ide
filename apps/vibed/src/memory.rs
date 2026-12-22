//! Claude's instruction and memory files for the Claude page:
//! `ListMemory`, `ReadMemory`, `WriteMemory`, `DeleteMemory`.
//!
//! Only a fixed allow-list can be touched:
//!
//! - the global `<claude dir>/CLAUDE.md`;
//! - `<project>/CLAUDE.md` of every known project;
//! - `*.md` files directly in `<claude dir>/projects/<slug>/memory/` of
//!   every known project, where `<slug>` is Claude Code's name for the
//!   project folder: its path with every character other than an ASCII
//!   letter or digit replaced by `-` (`/home/u/vibed/vibe-ide` →
//!   `-home-u-vibed-vibe-ide`).
//!
//! The `<claude dir>` is `$CLAUDE_CONFIG_DIR`, else `~/.claude`. A request
//! names one of those files by absolute path: it must match the list
//! exactly (no `..`, no other folders), and a symlink in its place is
//! refused, so nothing outside can be reached through one.
//!
//! These are Claude's own user-scope files: edits affect Claude everywhere
//! on the host, not just Vibe's sessions.

use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use vibe_proto::{ErrorCode, MemoryFileInfo, MemoryGroup, MemoryKind, MemoryList, ProjectInfo};

use crate::files::sha256_hex;

/// A failed memory request, for `ServerMsg::Error`.
pub(crate) type MemoryError = (ErrorCode, String);

/// The auto-memory index in every memory folder.
pub(crate) const INDEX_FILE: &str = "MEMORY.md";
/// The instructions file, global and per project.
pub(crate) const INSTRUCTIONS_FILE: &str = "CLAUDE.md";
/// Largest file read or written (Claude's memories are small).
const MAX_BYTES: usize = 1 << 20;

/// `$CLAUDE_CONFIG_DIR`, else `~/.claude`.
pub(crate) fn default_claude_dir() -> Option<PathBuf> {
    let nonempty = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
    match nonempty("CLAUDE_CONFIG_DIR") {
        Some(dir) => Some(PathBuf::from(dir)),
        None => crate::platform::home_dir().map(|h| h.join(".claude")),
    }
}

/// Claude Code's folder name for a project path: every character other
/// than an ASCII letter or digit becomes `-`.
pub(crate) fn project_slug(path: &Path) -> String {
    path.to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// What may be touched: the Claude dir and the known projects.
pub(crate) struct Roots {
    pub claude_dir: PathBuf,
    /// `(id, name, path)` of every known project.
    pub projects: Vec<(String, String, PathBuf)>,
}

/// What a path in the allow-list is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Allowed {
    pub path: PathBuf,
    pub kind: MemoryKind,
    /// The memory folder the file is in (memories and indexes).
    pub memory_dir: Option<PathBuf>,
}

impl Roots {
    pub fn new(claude_dir: PathBuf, projects: &[ProjectInfo]) -> Self {
        Self {
            claude_dir,
            projects: projects
                .iter()
                .map(|p| (p.id.clone(), p.name.clone(), PathBuf::from(&p.path)))
                .collect(),
        }
    }

    fn global_instructions(&self) -> PathBuf {
        self.claude_dir.join(INSTRUCTIONS_FILE)
    }

    /// `<claude dir>/projects/<slug>/memory`.
    pub fn memory_dir(&self, project: &Path) -> PathBuf {
        self.claude_dir
            .join("projects")
            .join(project_slug(project))
            .join("memory")
    }

    /// Where `path` stands in the allow-list; `InvalidRequest` if it isn't
    /// in it, or a symlink is in its place.
    pub fn check(&self, path: &str) -> Result<Allowed, MemoryError> {
        let bad = || {
            (
                ErrorCode::InvalidRequest,
                format!("{path} is not one of Claude's memory or instruction files"),
            )
        };
        let p = Path::new(path);
        if !p.is_absolute()
            || p.components()
                .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
        {
            return Err(bad());
        }
        let instructions = p == self.global_instructions()
            || self
                .projects
                .iter()
                .any(|(_, _, root)| p == root.join(INSTRUCTIONS_FILE));
        let allowed = if instructions {
            Allowed {
                path: p.to_path_buf(),
                kind: MemoryKind::Instructions,
                memory_dir: None,
            }
        } else {
            let (Some(parent), Some(name)) = (p.parent(), p.file_name()) else {
                return Err(bad());
            };
            let name = name.to_string_lossy();
            let in_memory_dir = self
                .projects
                .iter()
                .any(|(_, _, root)| self.memory_dir(root) == parent);
            if !in_memory_dir || !valid_memory_name(&name) {
                return Err(bad());
            }
            Allowed {
                path: p.to_path_buf(),
                kind: if name == INDEX_FILE {
                    MemoryKind::Index
                } else {
                    MemoryKind::Memory
                },
                memory_dir: Some(parent.to_path_buf()),
            }
        };
        if fs::symlink_metadata(&allowed.path).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err((
                ErrorCode::InvalidRequest,
                format!("{path} is a symlink; edit the file it points to on the server"),
            ));
        }
        Ok(allowed)
    }

    /// Every group: global first, then each project (by name).
    pub fn list(&self) -> MemoryList {
        let mut groups = vec![MemoryGroup {
            label: "Global".into(),
            project_id: None,
            memory_dir: None,
            files: vec![instructions_info(&self.global_instructions())],
        }];
        let mut projects = self.projects.clone();
        projects.sort_by_key(|a| a.1.to_lowercase());
        for (id, name, root) in projects {
            let dir = self.memory_dir(&root);
            let mut files = vec![instructions_info(&root.join(INSTRUCTIONS_FILE))];
            files.extend(memory_files(&dir));
            groups.push(MemoryGroup {
                label: name,
                project_id: Some(id),
                memory_dir: Some(dir.to_string_lossy().into_owned()),
                files,
            });
        }
        MemoryList { groups }
    }
}

/// `*.md`, a plain name (no hidden files, no separators).
fn valid_memory_name(name: &str) -> bool {
    name.len() > 3
        && name.len() <= 128
        && name.ends_with(".md")
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

fn instructions_info(path: &Path) -> MemoryFileInfo {
    MemoryFileInfo {
        path: path.to_string_lossy().into_owned(),
        kind: MemoryKind::Instructions,
        name: INSTRUCTIONS_FILE.into(),
        description: String::new(),
        exists: path.is_file(),
    }
}

/// The folder's `MEMORY.md` first, then its memories by name.
fn memory_files(dir: &Path) -> Vec<MemoryFileInfo> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut index = None;
    let mut out = Vec::new();
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let regular = e.file_type().is_ok_and(|t| t.is_file());
        if !regular || !valid_memory_name(&name) {
            continue;
        }
        let path = e.path();
        if name == INDEX_FILE {
            index = Some(MemoryFileInfo {
                path: path.to_string_lossy().into_owned(),
                kind: MemoryKind::Index,
                name,
                description: "The index Claude reads first".into(),
                exists: true,
            });
            continue;
        }
        let text = read_capped(&path).unwrap_or_default();
        let (fm_name, description) = frontmatter(&text);
        out.push(MemoryFileInfo {
            path: path.to_string_lossy().into_owned(),
            kind: MemoryKind::Memory,
            name: fm_name.unwrap_or_else(|| name.trim_end_matches(".md").to_string()),
            description: description.unwrap_or_default(),
            exists: true,
        });
    }
    out.sort_by_key(|a| a.name.to_lowercase());
    index.into_iter().chain(out).collect()
}

fn read_capped(path: &Path) -> std::io::Result<String> {
    let bytes = fs::read(path)?;
    if bytes.len() > MAX_BYTES {
        return Err(std::io::Error::other("file is larger than 1 MiB"));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The top-level `name:` and `description:` of a leading `---` YAML block.
pub(crate) fn frontmatter(text: &str) -> (Option<String>, Option<String>) {
    let mut lines = text.lines();
    if lines.next().map(str::trim_end) != Some("---") {
        return (None, None);
    }
    let (mut name, mut description) = (None, None);
    for line in lines {
        if line.trim_end() == "---" {
            break;
        }
        let unquote = |v: &str| {
            let v = v.trim();
            let q = v.len() >= 2
                && ((v.starts_with('"') && v.ends_with('"'))
                    || (v.starts_with('\'') && v.ends_with('\'')));
            if q { &v[1..v.len() - 1] } else { v }.to_string()
        };
        if let Some(v) = line.strip_prefix("name:") {
            name = Some(unquote(v)).filter(|v| !v.is_empty());
        } else if let Some(v) = line.strip_prefix("description:") {
            description = Some(unquote(v)).filter(|v| !v.is_empty());
        }
    }
    (name, description)
}

/// `index` without the lines linking to `file` (`- [Title](file) — ...`).
pub(crate) fn remove_index_entry(index: &str, file: &str) -> String {
    let targets = [format!("]({file})"), format!("](./{file})")];
    let mut out: String = index
        .split_inclusive('\n')
        .filter(|line| !targets.iter().any(|t| line.contains(t.as_str())))
        .collect();
    if index.ends_with('\n') && !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn io_error(path: &Path, e: std::io::Error) -> MemoryError {
    match e.kind() {
        ErrorKind::NotFound => (
            ErrorCode::NotFound,
            format!("{} does not exist", path.display()),
        ),
        _ => (ErrorCode::Io, format!("{}: {e}", path.display())),
    }
}

/// The allow-list as things are now: the Claude dir and every project.
pub(crate) fn roots(state: &crate::server::State) -> Result<Roots, MemoryError> {
    let dir = state.claude_paths().dir.ok_or((
        ErrorCode::NotFound,
        "Claude Code's folder (~/.claude) is unknown: HOME is not set".to_string(),
    ))?;
    let projects = state
        .projects
        .list()
        .map_err(|e| (ErrorCode::Io, format!("listing projects: {e}")))?;
    Ok(Roots::new(dir, &projects))
}

/// `(text, sha)` of an allowed file.
pub(crate) fn read(roots: &Roots, path: &str) -> Result<(String, String), MemoryError> {
    let a = roots.check(path)?;
    let bytes = fs::read(&a.path).map_err(|e| io_error(&a.path, e))?;
    if bytes.len() > MAX_BYTES {
        return Err((
            ErrorCode::InvalidRequest,
            format!("{path} is larger than 1 MiB"),
        ));
    }
    let text = String::from_utf8(bytes).map_err(|_| {
        (
            ErrorCode::InvalidRequest,
            format!("{path} is not UTF-8 text"),
        )
    })?;
    let sha = sha256_hex(text.as_bytes());
    Ok((text, sha))
}

/// Write an allowed file: replace it if it still has `expected_sha`, or
/// create it when `None`. Returns the new sha.
pub(crate) fn write(
    roots: &Roots,
    path: &str,
    text: &str,
    expected_sha: Option<&str>,
) -> Result<String, MemoryError> {
    let a = roots.check(path)?;
    if text.len() > MAX_BYTES {
        return Err((ErrorCode::InvalidRequest, "at most 1 MiB".into()));
    }
    match (fs::read(&a.path), expected_sha) {
        (Ok(_), None) => {
            return Err((ErrorCode::AlreadyExists, format!("{path} already exists")));
        }
        (Ok(now), Some(want)) if sha256_hex(&now) != want => {
            return Err((
                ErrorCode::Conflict,
                format!("{path} changed on the server since it was opened; reload it first"),
            ));
        }
        (Err(e), Some(_)) if e.kind() == ErrorKind::NotFound => {
            return Err((
                ErrorCode::Conflict,
                format!("{path} was deleted on the server since it was opened"),
            ));
        }
        (Err(e), _) if e.kind() != ErrorKind::NotFound => return Err(io_error(&a.path, e)),
        _ => {}
    }
    if let Some(parent) = a.path.parent() {
        // A project's memory folder may not exist yet (its first memory).
        fs::create_dir_all(parent).map_err(|e| io_error(parent, e))?;
    }
    vibe_config::edit::write_atomic(&a.path, text.as_bytes())
        .map_err(|e| (ErrorCode::Io, format!("{path}: {e}")))?;
    Ok(sha256_hex(text.as_bytes()))
}

/// Delete an allowed file; a memory also leaves its folder's `MEMORY.md`.
pub(crate) fn delete(roots: &Roots, path: &str) -> Result<(), MemoryError> {
    let a = roots.check(path)?;
    fs::remove_file(&a.path).map_err(|e| io_error(&a.path, e))?;
    if let (MemoryKind::Memory, Some(dir)) = (a.kind, &a.memory_dir) {
        let index = dir.join(INDEX_FILE);
        let file = a
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if let Ok(text) = fs::read_to_string(&index) {
            let new = remove_index_entry(&text, &file);
            if new != text {
                vibe_config::edit::write_atomic(&index, new.as_bytes())
                    .map_err(|e| (ErrorCode::Io, format!("{}: {e}", index.display())))?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roots(tmp: &Path) -> Roots {
        Roots {
            claude_dir: tmp.join("claude"),
            projects: vec![(
                "vibe-ide".into(),
                "vibe-ide".into(),
                tmp.join("vibed/vibe-ide"),
            )],
        }
    }

    #[test]
    fn slug_rule_matches_claude() {
        assert_eq!(
            project_slug(Path::new("/home/ubuntu/vibed/vibe-ide")),
            "-home-ubuntu-vibed-vibe-ide"
        );
        assert_eq!(
            project_slug(Path::new("/home/ubuntu/.vibe-dev/title")),
            "-home-ubuntu--vibe-dev-title"
        );
        assert_eq!(project_slug(Path::new("/a/b_c d")), "-a-b-c-d");
    }

    #[test]
    fn allow_list() {
        let tmp = tempfile::tempdir().unwrap();
        let r = roots(tmp.path());
        let mem = r.memory_dir(&tmp.path().join("vibed/vibe-ide"));
        let s = |p: PathBuf| p.to_string_lossy().into_owned();
        let ok = |p: String| r.check(&p).map(|a| a.kind);
        assert_eq!(
            ok(s(tmp.path().join("claude/CLAUDE.md"))),
            Ok(MemoryKind::Instructions)
        );
        assert_eq!(
            ok(s(tmp.path().join("vibed/vibe-ide/CLAUDE.md"))),
            Ok(MemoryKind::Instructions)
        );
        assert_eq!(ok(s(mem.join("MEMORY.md"))), Ok(MemoryKind::Index));
        assert_eq!(ok(s(mem.join("user-role.md"))), Ok(MemoryKind::Memory));
        assert_eq!(
            mem,
            tmp.path()
                .join("claude/projects")
                .join(project_slug(&tmp.path().join("vibed/vibe-ide")))
                .join("memory")
        );
        for bad in [
            "relative/CLAUDE.md".to_string(),
            s(tmp.path().join("claude/settings.json")),
            s(tmp.path().join("vibed/other/CLAUDE.md")),
            s(tmp.path().join("vibed/vibe-ide/src/CLAUDE.md")),
            s(mem.join("../../x/memory/a.md")),
            s(mem.join("../CLAUDE.md")),
            s(mem.join(".hidden.md")),
            s(mem.join("notes.txt")),
            s(mem.join("sub/a.md")),
        ] {
            assert!(r.check(&bad).is_err(), "{bad}");
        }
    }

    #[cfg(unix)]
    // Symlinks: creating them on Windows needs a privilege.
    #[cfg(unix)]
    #[test]
    fn symlinks_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let r = roots(tmp.path());
        let mem = r.memory_dir(&tmp.path().join("vibed/vibe-ide"));
        fs::create_dir_all(&mem).unwrap();
        fs::write(tmp.path().join("secret"), "s").unwrap();
        std::os::unix::fs::symlink(tmp.path().join("secret"), mem.join("leak.md")).unwrap();
        let p = mem.join("leak.md").to_string_lossy().into_owned();
        assert_eq!(r.check(&p).unwrap_err().0, ErrorCode::InvalidRequest);
        assert!(read(&r, &p).is_err());
        assert!(write(&r, &p, "x", None).is_err());
        assert_eq!(fs::read_to_string(tmp.path().join("secret")).unwrap(), "s");
        // Not listed either.
        let list = r.list();
        assert!(
            list.groups[1]
                .files
                .iter()
                .all(|f| !f.path.ends_with("leak.md"))
        );
    }

    #[test]
    fn frontmatter_name_and_description() {
        let text = "---\nname: user-role\ndescription: \"Who the user is\"\nmetadata:\n  type: user\n---\n\nBody\n";
        assert_eq!(
            frontmatter(text),
            (Some("user-role".into()), Some("Who the user is".into()))
        );
        assert_eq!(frontmatter("no frontmatter\nname: x\n"), (None, None));
    }

    #[test]
    fn index_line_removal() {
        let index = "- [User](user.md) — who\n- [Arch](arch.md) — layout\n- [Old](./user.md) — dup\nnot a link to user.md\n";
        assert_eq!(
            remove_index_entry(index, "user.md"),
            "- [Arch](arch.md) — layout\nnot a link to user.md\n"
        );
        // Another file of the same suffix stays.
        assert_eq!(
            remove_index_entry("- [A](a-user.md)\n", "user.md"),
            "- [A](a-user.md)\n"
        );
        assert_eq!(remove_index_entry("- [A](a.md)", "a.md"), "");
    }

    #[test]
    fn list_read_write_delete() {
        let tmp = tempfile::tempdir().unwrap();
        let r = roots(tmp.path());
        let mem = r.memory_dir(&tmp.path().join("vibed/vibe-ide"));
        fs::create_dir_all(&mem).unwrap();
        fs::create_dir_all(tmp.path().join("claude")).unwrap();
        fs::write(
            mem.join("MEMORY.md"),
            "- [User](user.md) — who\n- [Arch](arch.md) — layout\n",
        )
        .unwrap();
        fs::write(
            mem.join("user.md"),
            "---\nname: user\ndescription: Who\n---\nx\n",
        )
        .unwrap();
        fs::write(mem.join("arch.md"), "no frontmatter").unwrap();
        let list = r.list();
        assert_eq!(list.groups[0].label, "Global");
        assert!(!list.groups[0].files[0].exists);
        let files = &list.groups[1].files;
        let kinds: Vec<_> = files.iter().map(|f| (f.kind, f.name.as_str())).collect();
        assert_eq!(
            kinds,
            [
                (MemoryKind::Instructions, "CLAUDE.md"),
                (MemoryKind::Index, "MEMORY.md"),
                (MemoryKind::Memory, "arch"),
                (MemoryKind::Memory, "user"),
            ]
        );
        assert_eq!(files[3].description, "Who");

        // Create the global CLAUDE.md, then edit it with its sha.
        let global = tmp
            .path()
            .join("claude/CLAUDE.md")
            .to_string_lossy()
            .into_owned();
        let sha = write(&r, &global, "- one\n- two\n", None).unwrap();
        assert_eq!(
            write(&r, &global, "x", None).unwrap_err().0,
            ErrorCode::AlreadyExists
        );
        let (text, sha2) = read(&r, &global).unwrap();
        assert_eq!((text.as_str(), &sha2), ("- one\n- two\n", &sha));
        let sha3 = write(&r, &global, "- two\n", Some(&sha)).unwrap();
        // A stale sha (an agent changed it meanwhile) is a conflict.
        assert_eq!(
            write(&r, &global, "- three\n", Some(&sha)).unwrap_err().0,
            ErrorCode::Conflict
        );
        assert_eq!(read(&r, &global).unwrap(), ("- two\n".into(), sha3));

        // Deleting a memory drops its index line.
        let user = mem.join("user.md").to_string_lossy().into_owned();
        delete(&r, &user).unwrap();
        assert!(!mem.join("user.md").exists());
        assert_eq!(
            fs::read_to_string(mem.join("MEMORY.md")).unwrap(),
            "- [Arch](arch.md) — layout\n"
        );
        assert_eq!(delete(&r, &user).unwrap_err().0, ErrorCode::NotFound);

        // A first memory in a project without a memory folder creates it.
        fs::remove_dir_all(&mem).unwrap();
        let new = mem.join("first.md").to_string_lossy().into_owned();
        write(&r, &new, "hi", None).unwrap();
        assert!(mem.join("first.md").is_file());
    }
}
