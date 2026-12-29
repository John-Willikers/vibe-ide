//! The file finder's index: a breadth-first walk of a scope through
//! `ListDir`, a few folders in flight at a time, skipping heavy folders
//! (`.git`, `node_modules`, `target`, ...) and stopping at a file cap.

use std::collections::VecDeque;

use vibe_proto::DirEntry;

/// Folders never walked (still openable from the explorer).
pub const SKIPPED_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    ".venv",
    "venv",
    "__pycache__",
    ".cache",
    ".next",
    ".worktrees",
    // External projects' worktrees, next to them (vibe-config's
    // EXTERNAL_WORKTREES_DIR).
    ".vibe-worktrees",
];
/// Files indexed per scope at most.
pub const MAX_FILES: usize = 20_000;
/// Folders listed per scope at most.
pub const MAX_DIRS: usize = 4_000;
/// `ListDir` requests in flight at once.
pub const IN_FLIGHT: usize = 6;

/// Walk state for one scope.
#[derive(Debug, Clone)]
pub struct FileCrawl {
    pending: VecDeque<String>,
    in_flight: usize,
    files: Vec<String>,
    dirs_listed: usize,
    max_files: usize,
    max_dirs: usize,
    /// Stopped at a cap: the index is partial.
    pub truncated: bool,
}

impl Default for FileCrawl {
    fn default() -> Self {
        Self::with_caps(MAX_FILES, MAX_DIRS)
    }
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

impl FileCrawl {
    pub fn with_caps(max_files: usize, max_dirs: usize) -> Self {
        Self {
            pending: VecDeque::from([String::new()]),
            in_flight: 0,
            files: Vec::new(),
            dirs_listed: 0,
            max_files,
            max_dirs,
            truncated: false,
        }
    }

    /// Folders to request now (keeps at most `limit` in flight).
    pub fn next_dirs(&mut self, limit: usize) -> Vec<String> {
        let mut out = Vec::new();
        while self.in_flight < limit && !self.truncated {
            let Some(d) = self.pending.pop_front() else {
                break;
            };
            if self.dirs_listed >= self.max_dirs {
                self.truncated = true;
                self.pending.clear();
                break;
            }
            self.dirs_listed += 1;
            self.in_flight += 1;
            out.push(d);
        }
        out
    }

    /// The listing of `dir` arrived.
    pub fn on_listing(&mut self, dir: &str, entries: &[DirEntry]) {
        self.in_flight = self.in_flight.saturating_sub(1);
        let mut names: Vec<&DirEntry> = entries.iter().collect();
        names.sort_by(|a, b| a.name.cmp(&b.name));
        for e in names {
            if e.is_dir {
                if !self.truncated && !SKIPPED_DIRS.contains(&e.name.as_str()) {
                    self.pending.push_back(join(dir, &e.name));
                }
            } else if self.files.len() < self.max_files {
                self.files.push(join(dir, &e.name));
            } else {
                self.truncated = true;
                self.pending.clear();
                return;
            }
        }
    }

    /// Listing `dir` failed: skip it.
    pub fn on_error(&mut self, _dir: &str) {
        self.in_flight = self.in_flight.saturating_sub(1);
    }

    /// Nothing left to list or waiting.
    pub fn done(&self) -> bool {
        self.in_flight == 0 && (self.pending.is_empty() || self.truncated)
    }

    pub fn files(&self) -> &[String] {
        &self.files
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(name: &str, is_dir: bool) -> DirEntry {
        DirEntry {
            name: name.into(),
            is_dir,
            size: 0,
        }
    }

    #[test]
    fn walks_breadth_first_and_skips_heavy_dirs() {
        let mut c = FileCrawl::default();
        assert_eq!(c.next_dirs(4), [""]);
        assert_eq!(c.next_dirs(4), Vec::<String>::new(), "root in flight");
        c.on_listing(
            "",
            &[
                e("src", true),
                e("README.md", false),
                e(".git", true),
                e("node_modules", true),
                e("docs", true),
            ],
        );
        assert!(!c.done());
        assert_eq!(c.next_dirs(4), ["docs", "src"]);
        c.on_listing("src", &[e("main.rs", false), e("ui", true)]);
        c.on_error("docs");
        assert_eq!(c.next_dirs(4), ["src/ui"]);
        c.on_listing("src/ui", &[e("view.rs", false)]);
        assert!(c.done());
        assert_eq!(c.files(), ["README.md", "src/main.rs", "src/ui/view.rs"]);
        assert!(!c.truncated);
    }

    #[test]
    fn errors_skip_the_folder_and_finish() {
        // The root itself fails: done, empty.
        let mut c = FileCrawl::default();
        c.next_dirs(4);
        c.on_error("");
        assert!(c.done() && c.files().is_empty() && !c.truncated);
        // A failing subfolder doesn't stall the rest.
        let mut c = FileCrawl::default();
        c.next_dirs(4);
        c.on_listing("", &[e("a", true), e("b", true), e("top.txt", false)]);
        assert_eq!(c.next_dirs(1), ["a"], "one in flight at a time");
        assert!(c.next_dirs(1).is_empty());
        c.on_error("a");
        assert_eq!(c.next_dirs(1), ["b"]);
        c.on_listing("b", &[e("x.rs", false)]);
        assert!(c.done());
        assert_eq!(c.files(), ["top.txt", "b/x.rs"]);
        // A stray error never underflows the in-flight count.
        c.on_error("nope");
        assert!(c.done());
    }

    #[test]
    fn the_default_caps() {
        let mut c = FileCrawl::default();
        c.next_dirs(IN_FLIGHT);
        let many: Vec<DirEntry> = (0..MAX_FILES + 5)
            .map(|i| e(&format!("f{i:05}"), false))
            .collect();
        c.on_listing("", &many);
        assert!(c.truncated && c.done());
        assert_eq!(c.files().len(), MAX_FILES);
    }

    #[test]
    fn stops_at_the_caps() {
        let mut c = FileCrawl::with_caps(3, 100);
        c.next_dirs(1);
        c.on_listing(
            "",
            &[e("a", false), e("b", false), e("c", false), e("d", false)],
        );
        assert!(c.truncated && c.done());
        assert_eq!(c.files().len(), 3);

        let mut c = FileCrawl::with_caps(100, 2);
        c.next_dirs(8);
        c.on_listing("", &[e("x", true), e("y", true), e("z", true)]);
        assert_eq!(c.next_dirs(8), ["x"]);
        assert!(c.truncated);
        // Listings in flight still count; their folders aren't walked.
        c.on_listing("x", &[e("f", false), e("deeper", true)]);
        assert!(c.done());
        assert_eq!(c.files(), ["x/f"]);
        assert_eq!(c.next_dirs(8), Vec::<String>::new());
    }
}
