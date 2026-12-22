//! The explorer's lazily loaded directory tree: which folders are
//! expanded, which listings are loaded or loading, and the flattened rows
//! to render. One [`ExplorerTree`] exists per file scope (project root or a
//! session's worktree).
//!
//! Paths are relative to the scope root, `/`-separated; `""` is the root.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use vibe_proto::{ChangedFile, DirEntry};

use super::files::{self, FileTone};

/// One visible row of the explorer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// Relative path of the entry.
    pub path: String,
    pub name: String,
    /// 0 for entries directly in the root.
    pub depth: usize,
    pub is_dir: bool,
    pub expanded: bool,
    /// A listing for this (expanded) folder is in flight.
    pub loading: bool,
    /// Listing this folder failed.
    pub error: Option<String>,
}

/// What a click on a folder row did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Toggle {
    /// Expanded, children already known (they may still be refreshed).
    Expanded,
    /// Expanded, children unknown: fetch them.
    NeedsLoad,
    Collapsed,
}

#[derive(Debug, Default, Clone)]
pub struct ExplorerTree {
    /// Loaded listings by folder path.
    children: HashMap<String, Vec<DirEntry>>,
    /// Expanded folders (the root is always expanded).
    expanded: HashSet<String>,
    /// Folders with a listing in flight.
    loading: HashSet<String>,
    errors: HashMap<String, String>,
    /// [`ExplorerTree::rows`], until the next change.
    rows_cache: RefCell<Option<Rc<Vec<Row>>>>,
}

/// `parent/name`, or `name` in the root.
pub fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    }
}

impl ExplorerTree {
    pub fn is_loaded(&self, dir: &str) -> bool {
        self.children.contains_key(dir)
    }

    pub fn is_loading(&self, dir: &str) -> bool {
        self.loading.contains(dir)
    }

    pub fn is_expanded(&self, dir: &str) -> bool {
        dir.is_empty() || self.expanded.contains(dir)
    }

    fn invalidate(&mut self) {
        self.rows_cache.get_mut().take();
    }

    /// Whether `dir` still belongs in the tree: the root, or a folder
    /// listed in its (loaded) parent. A listing that arrives for a folder
    /// that has since disappeared is ignored.
    fn is_known_dir(&self, dir: &str) -> bool {
        if dir.is_empty() {
            return true;
        }
        let (parent, name) = dir.rsplit_once('/').unwrap_or(("", dir));
        self.children
            .get(parent)
            .is_some_and(|es| es.iter().any(|e| e.is_dir && e.name == name))
    }

    /// Record that a listing of `dir` was requested.
    pub fn start_load(&mut self, dir: &str) {
        self.loading.insert(dir.to_string());
        self.invalidate();
    }

    /// Store a listing. Folders that vanished from it are forgotten
    /// (with everything below them). Returns false (and changes nothing)
    /// when `dir` itself is no longer in the tree.
    pub fn set_children(&mut self, dir: &str, entries: Vec<DirEntry>) -> bool {
        if !self.is_known_dir(dir) {
            self.loading.remove(dir);
            return false;
        }
        self.invalidate();
        self.loading.remove(dir);
        self.errors.remove(dir);
        if let Some(old) = self.children.get(dir) {
            let gone: Vec<String> = old
                .iter()
                .filter(|o| o.is_dir && !entries.iter().any(|n| n.is_dir && n.name == o.name))
                .map(|o| join(dir, &o.name))
                .collect();
            for g in gone {
                self.forget_below(&g);
            }
        }
        self.children.insert(dir.to_string(), entries);
        true
    }

    /// A listing of `dir` failed.
    pub fn set_error(&mut self, dir: &str, error: String) {
        self.invalidate();
        self.loading.remove(dir);
        if self.is_known_dir(dir) {
            self.errors.insert(dir.to_string(), error);
        }
    }

    fn forget_below(&mut self, dir: &str) {
        let prefix = format!("{dir}/");
        let under = |p: &String| p == dir || p.starts_with(&prefix);
        self.children.retain(|p, _| !under(p));
        self.expanded.retain(|p| !under(p));
        self.loading.retain(|p| !under(p));
        self.errors.retain(|p, _| !under(p));
    }

    /// Expand or collapse a folder.
    pub fn toggle(&mut self, dir: &str) -> Toggle {
        if dir.is_empty() {
            return Toggle::Expanded;
        }
        self.invalidate();
        if self.expanded.remove(dir) {
            return Toggle::Collapsed;
        }
        self.expanded.insert(dir.to_string());
        if self.is_loaded(dir) || self.is_loading(dir) {
            Toggle::Expanded
        } else {
            Toggle::NeedsLoad
        }
    }

    /// Expand `dir` and its parents (so a new entry in it shows). True
    /// when some of them still need a listing: see [`Self::unloaded_chain`].
    pub fn expand(&mut self, dir: &str) -> bool {
        self.invalidate();
        let mut at = String::new();
        for part in dir.split('/').filter(|p| !p.is_empty()) {
            at = join(&at, part);
            self.expanded.insert(at.clone());
        }
        !self.unloaded_chain(dir).is_empty()
    }

    /// `dir` and its parents, parents first, that are neither loaded nor
    /// loading.
    pub fn unloaded_chain(&self, dir: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut at = String::new();
        for part in std::iter::once("").chain(dir.split('/').filter(|p| !p.is_empty())) {
            at = join(&at, part);
            if !self.is_loaded(&at) && !self.is_loading(&at) {
                out.push(at.clone());
            }
        }
        out
    }

    /// Collapse every folder.
    pub fn collapse_all(&mut self) {
        self.invalidate();
        self.expanded.clear();
    }

    /// Folders whose listings should be re-fetched to refresh what is on
    /// screen: the root plus every expanded folder whose parents are all
    /// expanded too, parents first.
    pub fn visible_dirs(&self) -> Vec<String> {
        let mut out = vec![String::new()];
        let mut i = 0;
        while i < out.len() {
            let dir = out[i].clone();
            if let Some(entries) = self.children.get(&dir) {
                for e in entries.iter().filter(|e| e.is_dir) {
                    let p = join(&dir, &e.name);
                    if self.expanded.contains(&p) {
                        out.push(p);
                    }
                }
            }
            i += 1;
        }
        out
    }

    /// The rows to render, depth-first in listing order. Cached until the
    /// tree changes, so rendering doesn't rebuild them every frame.
    pub fn rows(&self) -> Rc<Vec<Row>> {
        self.rows_cache
            .borrow_mut()
            .get_or_insert_with(|| {
                let mut out = Vec::new();
                self.push_rows("", 0, &mut out);
                Rc::new(out)
            })
            .clone()
    }

    fn push_rows(&self, dir: &str, depth: usize, out: &mut Vec<Row>) {
        let Some(entries) = self.children.get(dir) else {
            return;
        };
        for e in entries {
            let path = join(dir, &e.name);
            let expanded = e.is_dir && self.expanded.contains(&path);
            out.push(Row {
                name: e.name.clone(),
                depth,
                is_dir: e.is_dir,
                expanded,
                loading: expanded && self.loading.contains(&path),
                error: if expanded {
                    self.errors.get(&path).cloned()
                } else {
                    None
                },
                path: path.clone(),
            });
            if expanded {
                self.push_rows(&path, depth + 1, out);
            }
        }
    }

    /// Root listing error, if the root could not be listed.
    pub fn root_error(&self) -> Option<&str> {
        self.errors.get("").map(String::as_str)
    }
}

/// Where the explorer shows a name being typed, among `rows`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditSlot {
    /// Row index the edit box takes.
    pub index: usize,
    pub depth: usize,
    /// It takes the place of the row at `index` (a rename) instead of
    /// going in before it.
    pub replaces: bool,
}

/// A new entry in `dir` goes first among its children (right below the
/// folder's row; the very top for the root); a rename of `path` replaces
/// its row. `None` when that row isn't shown.
pub fn edit_slot(rows: &[Row], dir: Option<&str>, rename: Option<&str>) -> Option<EditSlot> {
    if let Some(path) = rename {
        let index = rows.iter().position(|r| r.path == path)?;
        return Some(EditSlot {
            index,
            depth: rows[index].depth,
            replaces: true,
        });
    }
    let dir = dir.unwrap_or("");
    if dir.is_empty() {
        return Some(EditSlot {
            index: 0,
            depth: 0,
            replaces: false,
        });
    }
    let at = rows.iter().position(|r| r.path == dir && r.is_dir)?;
    Some(EditSlot {
        index: at + 1,
        depth: rows[at].depth + 1,
        replaces: false,
    })
}

/// Git status of explorer rows, VS Code style: a changed file gets its
/// status letter and color; a folder takes the color of the most notable
/// change below it (deleted files included, though they have no row).
#[derive(Debug, Default)]
pub struct GitMarks {
    files: HashMap<String, (char, FileTone)>,
    dirs: HashMap<String, FileTone>,
}

/// Which tone a folder shows when the files below it differ: an edit of
/// existing code stands out over new files.
fn tone_rank(tone: FileTone) -> u8 {
    match tone {
        FileTone::Modified => 4,
        FileTone::Deleted => 3,
        FileTone::Renamed => 2,
        FileTone::Added => 1,
        FileTone::Untracked => 0,
    }
}

impl GitMarks {
    pub fn new(changed: &[ChangedFile]) -> Self {
        let mut marks = Self::default();
        for f in changed {
            let (letter, tone) = files::file_status(&f.status);
            let path = f.path.trim_end_matches('/');
            marks.files.insert(path.to_string(), (letter, tone));
            let mut dir = path;
            while let Some((parent, _)) = dir.rsplit_once('/') {
                dir = parent;
                let slot = marks.dirs.entry(dir.to_string()).or_insert(tone);
                if tone_rank(tone) > tone_rank(*slot) {
                    *slot = tone;
                }
            }
        }
        marks
    }

    /// Status letter and tone of the row at `path`, if it has changes
    /// (a folder: below it; no letter).
    pub fn get(&self, path: &str, is_dir: bool) -> Option<(Option<char>, FileTone)> {
        if is_dir {
            self.dirs.get(path).map(|t| (None, *t))
        } else {
            self.files.get(path).map(|(l, t)| (Some(*l), *t))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibe_proto::FileStatus;

    fn changed(path: &str, status: FileStatus) -> ChangedFile {
        ChangedFile {
            path: path.into(),
            status,
            additions: 0,
            deletions: 0,
            agents: vec![],
            uncertain: false,
            stamp: 0,
        }
    }

    #[test]
    fn git_marks_color_files_and_their_folders() {
        let m = GitMarks::new(&[
            changed("src/ui/new.rs", FileStatus::Untracked),
            changed("src/ui/old.rs", FileStatus::Modified),
            changed("src/net/gone.rs", FileStatus::Deleted),
            changed("docs/a.md", FileStatus::Added),
            changed(
                "top.txt",
                FileStatus::Renamed {
                    from: "t.txt".into(),
                },
            ),
        ]);
        assert_eq!(
            m.get("src/ui/new.rs", false),
            Some((Some('U'), FileTone::Untracked))
        );
        assert_eq!(
            m.get("src/ui/old.rs", false),
            Some((Some('M'), FileTone::Modified))
        );
        assert_eq!(
            m.get("top.txt", false),
            Some((Some('R'), FileTone::Renamed))
        );
        // folders: the most notable change below them, no letter
        assert_eq!(m.get("src/ui", true), Some((None, FileTone::Modified)));
        assert_eq!(m.get("src/net", true), Some((None, FileTone::Deleted)));
        assert_eq!(m.get("src", true), Some((None, FileTone::Modified)));
        assert_eq!(m.get("docs", true), Some((None, FileTone::Added)));
        // unchanged, or the wrong kind of row
        assert_eq!(m.get("src/ui/lib.rs", false), None);
        assert_eq!(m.get("src", false), None);
        assert_eq!(m.get("top.txt", true), None);
        assert_eq!(m.get("sr", true), None);
    }

    fn d(name: &str) -> DirEntry {
        DirEntry {
            name: name.into(),
            is_dir: true,
            size: 0,
        }
    }

    fn f(name: &str) -> DirEntry {
        DirEntry {
            name: name.into(),
            is_dir: false,
            size: 1,
        }
    }

    fn paths(t: &ExplorerTree) -> Vec<(String, usize)> {
        t.rows().iter().map(|r| (r.path.clone(), r.depth)).collect()
    }

    #[test]
    fn listing_for_a_vanished_folder_is_ignored() {
        let mut t = ExplorerTree::default();
        t.set_children("", vec![d("a")]);
        t.toggle("a");
        t.start_load("a");
        // "a" disappears before its listing arrives
        assert!(t.set_children("", vec![f("x")]));
        assert!(!t.set_children("a", vec![f("ghost")]));
        assert!(!t.is_loaded("a") && !t.is_loading("a"));
        assert_eq!(paths(&t), [("x".to_string(), 0)]);
        // nor for a folder whose parent was never listed
        assert!(!t.set_children("p/q", vec![]));
        t.set_error("p/q", "nope".into());
        assert_eq!(t.rows().len(), 1);
    }

    #[test]
    fn rows_are_cached_until_a_change() {
        let mut t = ExplorerTree::default();
        t.set_children("", vec![d("a"), f("b")]);
        let r1 = t.rows();
        assert!(Rc::ptr_eq(&r1, &t.rows()), "unchanged tree: same rows");
        t.toggle("a");
        let r2 = t.rows();
        assert!(!Rc::ptr_eq(&r1, &r2));
        assert!(r2[0].expanded);
        t.start_load("a");
        assert!(t.rows()[0].loading);
        t.set_children("a", vec![f("c")]);
        assert_eq!(t.rows().len(), 3);
        t.set_error("a", "x".into());
        assert_eq!(t.rows()[0].error.as_deref(), Some("x"));
    }

    #[test]
    fn join_paths() {
        assert_eq!(join("", "a"), "a");
        assert_eq!(join("a/b", "c"), "a/b/c");
    }

    #[test]
    fn root_rows_and_lazy_expansion() {
        let mut t = ExplorerTree::default();
        assert!(t.rows().is_empty());
        assert!(!t.is_loaded(""));
        t.start_load("");
        assert!(t.is_loading(""));
        t.set_children("", vec![d("src"), f("README.md")]);
        assert!(!t.is_loading(""));
        assert_eq!(
            paths(&t),
            [("src".to_string(), 0), ("README.md".to_string(), 0)]
        );

        assert_eq!(t.toggle("src"), Toggle::NeedsLoad);
        t.start_load("src");
        let row = &t.rows()[0];
        assert!(row.expanded && row.loading);
        t.set_children("src", vec![d("ui"), f("main.rs")]);
        assert_eq!(
            paths(&t),
            [
                ("src".to_string(), 0),
                ("src/ui".to_string(), 1),
                ("src/main.rs".to_string(), 1),
                ("README.md".to_string(), 0),
            ]
        );

        // Collapse hides the children but keeps them cached.
        assert_eq!(t.toggle("src"), Toggle::Collapsed);
        assert_eq!(paths(&t).len(), 2);
        assert_eq!(t.toggle("src"), Toggle::Expanded);
        assert_eq!(paths(&t).len(), 4);
    }

    #[test]
    fn visible_dirs_lists_expanded_chain_parents_first() {
        let mut t = ExplorerTree::default();
        t.set_children("", vec![d("a"), d("b")]);
        t.toggle("a");
        t.set_children("a", vec![d("x")]);
        t.toggle("a/x");
        t.set_children("a/x", vec![f("f")]);
        t.toggle("b"); // expanded but not loaded: still refreshed
        assert_eq!(t.visible_dirs(), ["", "a", "b", "a/x"]);
        // collapsing a hides a/x from the refresh set
        t.toggle("a");
        assert_eq!(t.visible_dirs(), ["", "b"]);
    }

    #[test]
    fn refreshed_listing_drops_vanished_folders() {
        let mut t = ExplorerTree::default();
        t.set_children("", vec![d("a"), f("x")]);
        t.toggle("a");
        t.set_children("a", vec![d("deep")]);
        t.toggle("a/deep");
        t.set_children("a/deep", vec![f("y")]);
        t.set_children("", vec![f("x"), f("z")]);
        assert_eq!(paths(&t), [("x".to_string(), 0), ("z".to_string(), 0)]);
        assert!(!t.is_loaded("a") && !t.is_expanded("a") && !t.is_loaded("a/deep"));
    }

    #[test]
    fn errors_show_on_expanded_folder_and_clear_on_success() {
        let mut t = ExplorerTree::default();
        t.set_children("", vec![d("locked")]);
        t.toggle("locked");
        t.start_load("locked");
        t.set_error("locked", "permission denied".into());
        let r = &t.rows()[0];
        assert_eq!(r.error.as_deref(), Some("permission denied"));
        assert!(!r.loading);
        t.set_children("locked", vec![]);
        assert_eq!(t.rows()[0].error, None);
        t.set_error("", "gone".into());
        assert_eq!(t.root_error(), Some("gone"));
        assert_eq!(t.toggle(""), Toggle::Expanded);
    }

    #[test]
    fn expand_opens_the_chain_and_reports_unloaded() {
        let mut t = ExplorerTree::default();
        t.set_children("", vec![d("src")]);
        t.set_children("src", vec![d("a")]);
        assert!(t.expand("src/a"), "src/a isn't loaded");
        assert_eq!(t.unloaded_chain("src/a"), vec!["src/a".to_string()]);
        assert!(t.is_expanded("src") && t.is_expanded("src/a"));
        t.set_children("src/a", vec![f("x.rs")]);
        assert!(!t.expand("src/a"));
        t.collapse_all();
        assert!(!t.is_expanded("src"));
        assert_eq!(paths(&t), vec![("src".to_string(), 0)]);
    }

    #[test]
    fn edit_slots() {
        let mut t = ExplorerTree::default();
        t.set_children("", vec![d("src"), f("README.md")]);
        t.toggle("src");
        t.set_children("src", vec![f("main.rs")]);
        let rows = t.rows();
        let slot = |dir, rename| edit_slot(&rows, dir, rename);
        assert_eq!(
            slot(None, None),
            Some(EditSlot {
                index: 0,
                depth: 0,
                replaces: false
            })
        );
        assert_eq!(
            slot(Some("src"), None),
            Some(EditSlot {
                index: 1,
                depth: 1,
                replaces: false
            })
        );
        assert_eq!(
            slot(None, Some("README.md")),
            Some(EditSlot {
                index: 2,
                depth: 0,
                replaces: true
            })
        );
        assert_eq!(slot(Some("nope"), None), None);
    }
}
