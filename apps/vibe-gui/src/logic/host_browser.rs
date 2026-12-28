//! The "Add existing folder" browser: one folder of the daemon's host at a
//! time (`BrowseHost`), with a folder selection, a hidden-entries filter
//! and a breadcrumb. Paths are the daemon's: `/` on Unix, `\` on Windows,
//! whatever this GUI runs on.

use vibe_proto::HostDirEntry;

/// One `HostDirListing` and what the user did with it.
#[derive(Debug, Default)]
pub struct HostBrowser {
    /// The listed folder (absolute, as the daemon normalized it); empty
    /// until the first listing arrives.
    pub path: String,
    pub parent: Option<String>,
    /// Drive roots on Windows, `["/"]` on Unix.
    pub roots: Vec<String>,
    entries: Vec<HostDirEntry>,
    /// Name of the selected folder in [`Self::path`].
    selected: Option<String>,
    pub show_hidden: bool,
    /// A `BrowseHost` is in flight.
    pub loading: bool,
    /// Why the last `BrowseHost` failed; the old listing stays usable.
    pub error: Option<String>,
    /// Bumped per request, so only the latest navigation's reply applies.
    seq: u64,
}

impl HostBrowser {
    /// Start a request: returns its token for [`Self::is_current`].
    pub fn begin(&mut self) -> u64 {
        self.seq += 1;
        self.loading = true;
        self.seq
    }

    pub fn is_current(&self, token: u64) -> bool {
        self.seq == token
    }

    /// A listing arrived: show it, selection cleared.
    pub fn set_listing(
        &mut self,
        path: String,
        parent: Option<String>,
        roots: Vec<String>,
        entries: Vec<HostDirEntry>,
    ) {
        self.path = path;
        self.parent = parent;
        self.roots = roots;
        self.entries = entries;
        self.selected = None;
        self.loading = false;
        self.error = None;
    }

    pub fn set_error(&mut self, error: String) {
        self.loading = false;
        self.error = Some(error);
    }

    /// The entries to show, daemon order (folders first); dot entries only
    /// with [`Self::show_hidden`].
    pub fn visible(&self) -> impl Iterator<Item = &HostDirEntry> {
        self.entries
            .iter()
            .filter(|e| self.show_hidden || !e.name.starts_with('.'))
    }

    /// Whether [`Self::visible`] leaves dot entries out.
    pub fn hides_some(&self) -> bool {
        !self.show_hidden && self.entries.iter().any(|e| e.name.starts_with('.'))
    }

    pub fn selected(&self) -> Option<&str> {
        self.selected.as_deref()
    }

    /// Select folder `name` (files can't be selected). Returns whether it
    /// was selected.
    pub fn select(&mut self, name: &str) -> bool {
        let ok = self.visible().any(|e| e.is_dir && e.name == name);
        if ok {
            self.selected = Some(name.to_string());
        }
        ok
    }

    pub fn toggle_hidden(&mut self) {
        self.show_hidden = !self.show_hidden;
        if self
            .selected
            .as_deref()
            .is_some_and(|s| !self.show_hidden && s.starts_with('.'))
        {
            self.selected = None;
        }
    }

    /// Move the selection to the next (`down`) or previous visible folder,
    /// from the first (or last) one when nothing is selected. Returns the
    /// new selection.
    pub fn step(&mut self, down: bool) -> Option<&str> {
        let folders: Vec<&str> = self
            .visible()
            .filter(|e| e.is_dir)
            .map(|e| e.name.as_str())
            .collect();
        let last = folders.len().checked_sub(1)?;
        let at = self
            .selected
            .as_deref()
            .and_then(|s| folders.iter().position(|f| *f == s));
        let next = match (at, down) {
            (None, true) => 0,
            (None, false) => last,
            (Some(i), true) => (i + 1).min(last),
            (Some(i), false) => i.saturating_sub(1),
        };
        self.selected = Some(folders[next].to_string());
        self.selected.as_deref()
    }

    /// Index of the selected entry among [`Self::visible`].
    pub fn selected_index(&self) -> Option<usize> {
        let s = self.selected.as_deref()?;
        self.visible().position(|e| e.name == s)
    }

    /// Full path of `name` inside the listed folder.
    pub fn child_path(&self, name: &str) -> String {
        join(&self.path, name)
    }

    /// The selected folder's full path, else the listed folder's: what the
    /// path box shows.
    pub fn chosen_path(&self) -> String {
        match &self.selected {
            Some(s) => self.child_path(s),
            None => self.path.clone(),
        }
    }

    /// The root [`Self::path`] is on (for highlighting a drive chip).
    pub fn current_root(&self) -> Option<&str> {
        self.roots
            .iter()
            .filter(|r| starts_with_ci(&self.path, r.trim_end_matches(['\\', '/'])))
            .max_by_key(|r| r.len())
            .map(String::as_str)
    }

    /// The breadcrumb: (label, full path) from the root down to
    /// [`Self::path`].
    pub fn crumbs(&self) -> Vec<(String, String)> {
        crumbs(&self.path)
    }
}

fn starts_with_ci(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len()
        && s.is_char_boundary(prefix.len())
        && s[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// The daemon's separator for `path`: `\` for a Windows path (`C:\...`,
/// `\\server\...`), `/` otherwise.
pub fn separator(path: &str) -> char {
    if is_windows_path(path) { '\\' } else { '/' }
}

fn is_windows_path(path: &str) -> bool {
    let b = path.as_bytes();
    (b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic()) || path.starts_with("\\\\")
}

/// `dir` joined with `name`, with `dir`'s separator.
pub fn join(dir: &str, name: &str) -> String {
    let sep = separator(dir);
    if dir.ends_with(sep) {
        format!("{dir}{name}")
    } else {
        format!("{dir}{sep}{name}")
    }
}

/// (label, full path) for each folder from the root down to `path`:
/// `/home/me` gives `/`, `home`, `me`; `C:\Users\me` gives `C:\`, `Users`,
/// `me`.
pub fn crumbs(path: &str) -> Vec<(String, String)> {
    let sep = separator(path);
    let (root, rest) = if sep == '\\' {
        if let Some(unc) = path.strip_prefix("\\\\") {
            // \\server\share is the root of a UNC path.
            let mut it = unc.splitn(3, '\\');
            let server = it.next().unwrap_or("");
            let share = it.next().unwrap_or("");
            (format!("\\\\{server}\\{share}\\"), it.next().unwrap_or(""))
        } else {
            (
                format!("{}\\", &path[..2]),
                path[2..].trim_start_matches('\\'),
            )
        }
    } else if let Some(rest) = path.strip_prefix('/') {
        ("/".to_string(), rest)
    } else {
        return Vec::new();
    };
    let mut out = vec![(root.clone(), root.clone())];
    let mut full = root;
    for part in rest.split(sep).filter(|p| !p.is_empty()) {
        full = join(&full, part);
        out.push((part.to_string(), full.clone()));
    }
    out
}

/// Whether two of the daemon's paths name the same folder, ignoring a
/// trailing separator (and case, for Windows drive paths).
pub fn same_path(a: &str, b: &str) -> bool {
    fn trim(p: &str) -> &str {
        let t = p.trim_end_matches(['/', '\\']);
        if t.is_empty() || t.ends_with(':') {
            p
        } else {
            t
        }
    }
    let (a, b) = (trim(a), trim(b));
    if separator(b) == '\\' {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(name: &str) -> HostDirEntry {
        HostDirEntry {
            name: name.into(),
            is_dir: true,
            size: 0,
            is_git_repo: false,
        }
    }

    fn f(name: &str) -> HostDirEntry {
        HostDirEntry {
            name: name.into(),
            is_dir: false,
            size: 1,
            is_git_repo: false,
        }
    }

    fn browser(path: &str) -> HostBrowser {
        let mut b = HostBrowser::default();
        b.set_listing(
            path.into(),
            None,
            vec!["/".into()],
            vec![d(".config"), d("a"), d("b"), f(".env"), f("notes.txt")],
        );
        b
    }

    fn names(b: &HostBrowser) -> Vec<&str> {
        b.visible().map(|e| e.name.as_str()).collect()
    }

    #[test]
    fn hidden_entries_only_on_request() {
        let mut b = browser("/home/me");
        assert_eq!(names(&b), ["a", "b", "notes.txt"]);
        assert!(b.hides_some());
        b.toggle_hidden();
        assert!(!b.hides_some());
        assert_eq!(names(&b), [".config", "a", "b", ".env", "notes.txt"]);
        assert!(b.select(".config"));
        b.toggle_hidden();
        assert_eq!(b.selected(), None, "a hidden selection is dropped");
    }

    #[test]
    fn only_folders_can_be_selected() {
        let mut b = browser("/home/me");
        assert!(!b.select("notes.txt"));
        assert!(!b.select(".config"), "hidden");
        assert!(!b.select("missing"));
        assert_eq!(b.chosen_path(), "/home/me");
        assert!(b.select("b"));
        assert_eq!(b.chosen_path(), "/home/me/b");
        assert_eq!(b.selected_index(), Some(1));
    }

    #[test]
    fn stepping_skips_files_and_stops_at_the_ends() {
        let mut b = browser("/");
        assert_eq!(b.step(true), Some("a"));
        assert_eq!(b.step(true), Some("b"));
        assert_eq!(b.step(true), Some("b"));
        assert_eq!(b.step(false), Some("a"));
        assert_eq!(b.step(false), Some("a"));
        assert_eq!(b.chosen_path(), "/a");
        let mut empty = HostBrowser::default();
        assert_eq!(empty.step(true), None);
        let mut up = browser("/");
        assert_eq!(up.step(false), Some("b"));
    }

    #[test]
    fn new_listing_clears_selection_and_error() {
        let mut b = browser("/home/me");
        b.select("a");
        let t = b.begin();
        assert!(b.loading && b.is_current(t));
        let t2 = b.begin();
        assert!(!b.is_current(t));
        b.set_error("denied".into());
        assert!(!b.loading);
        assert_eq!(b.selected(), Some("a"), "an error keeps the old listing");
        assert!(b.is_current(t2));
        b.set_listing("/home".into(), Some("/".into()), vec!["/".into()], vec![]);
        assert_eq!((b.selected(), b.error.as_deref()), (None, None));
    }

    #[test]
    fn joins_with_the_daemons_separator() {
        assert_eq!(join("/home/me", "x"), "/home/me/x");
        assert_eq!(join("/", "x"), "/x");
        assert_eq!(join(r"C:\Users", "me"), r"C:\Users\me");
        assert_eq!(join(r"C:\", "Users"), r"C:\Users");
    }

    #[test]
    fn crumbs_for_unix_and_windows() {
        let c = |p| -> Vec<(String, String)> { crumbs(p) };
        assert_eq!(
            c("/home/me"),
            vec![
                ("/".into(), "/".into()),
                ("home".into(), "/home".into()),
                ("me".into(), "/home/me".into()),
            ]
        );
        assert_eq!(c("/"), vec![("/".into(), "/".into())]);
        assert_eq!(
            c(r"C:\Users\me"),
            vec![
                (r"C:\".into(), r"C:\".into()),
                ("Users".into(), r"C:\Users".into()),
                ("me".into(), r"C:\Users\me".into()),
            ]
        );
        assert_eq!(c(r"D:\"), vec![(r"D:\".into(), r"D:\".into())]);
        assert_eq!(
            c(r"\\nas\share\x"),
            vec![
                (r"\\nas\share\".into(), r"\\nas\share\".into()),
                ("x".into(), r"\\nas\share\x".into()),
            ]
        );
        assert!(c("").is_empty());
    }

    #[test]
    fn same_path_ignores_trailing_separators() {
        assert!(same_path("/home/me/", "/home/me"));
        assert!(same_path("/", "/"));
        assert!(!same_path("/home/Me", "/home/me"));
        assert!(!same_path("/home", "/"));
        assert!(same_path(r"c:\users\", r"C:\Users"));
        assert!(same_path(r"C:\", r"C:\"));
        assert!(!same_path(r"D:\", r"C:\"));
    }

    #[test]
    fn current_root_matches_the_drive() {
        let mut b = HostBrowser::default();
        b.set_listing(
            r"d:\games".into(),
            Some(r"d:\".into()),
            vec![r"C:\".into(), r"D:\".into()],
            vec![],
        );
        assert_eq!(b.current_root(), Some(r"D:\"));
        let b = browser("/srv");
        assert_eq!(b.current_root(), Some("/"));
    }
}
