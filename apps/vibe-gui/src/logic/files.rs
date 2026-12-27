//! Changed-file tabs and the read-only file view: status letters, ordering,
//! path splitting, editor language by extension, binary/size labels.

use std::collections::HashMap;
use std::time::Instant;

use vibe_proto::{ChangedFile, FileStatus};

/// How a file status letter is coloured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileTone {
    Added,
    Modified,
    Deleted,
    Renamed,
    Untracked,
}

/// One-letter status (A/M/D/R/U) and its tone.
pub fn file_status(status: &FileStatus) -> (char, FileTone) {
    match status {
        FileStatus::Added => ('A', FileTone::Added),
        FileStatus::Modified => ('M', FileTone::Modified),
        FileStatus::Deleted => ('D', FileTone::Deleted),
        FileStatus::Renamed { .. } => ('R', FileTone::Renamed),
        FileStatus::Untracked => ('U', FileTone::Untracked),
    }
}

/// File tabs in path order (case-insensitive, then exact for stability).
pub fn sorted_files(files: &[ChangedFile]) -> Vec<&ChangedFile> {
    let mut v: Vec<_> = files.iter().collect();
    v.sort_by(|a, b| {
        a.path
            .to_lowercase()
            .cmp(&b.path.to_lowercase())
            .then_with(|| a.path.cmp(&b.path))
    });
    v
}

/// What the GUI has seen of one changed file of a session: its last
/// stamp, when that stamp last changed, and how often it did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileActivity {
    pub stamp: u64,
    /// When the GUI saw the stamp change (or the file appear) last; `None`
    /// for files already changed when the GUI first listed the session.
    pub last_changed_at: Option<Instant>,
    /// Stamp changes seen (a file appearing counts as one).
    pub changes: u32,
}

/// A session's [`FileActivity`] by path.
pub type ActivityMap = HashMap<String, FileActivity>;

/// Fold a session's file list into its activity record. `first`: the
/// first listing of the session, whose files have no known change time.
/// Files no longer listed are dropped. True when the set of files or any
/// stamp changed (the tab order may move).
pub fn record_activity(
    activity: &mut ActivityMap,
    files: &[ChangedFile],
    first: bool,
    now: Instant,
) -> bool {
    let mut moved = false;
    let before = activity.len();
    activity.retain(|path, _| files.iter().any(|f| &f.path == path));
    if activity.len() != before {
        moved = true;
    }
    for f in files {
        match activity.get_mut(&f.path) {
            Some(a) => {
                if a.stamp != f.stamp {
                    a.stamp = f.stamp;
                    a.last_changed_at = Some(now);
                    a.changes = a.changes.saturating_add(1);
                    moved = true;
                }
            }
            None => {
                activity.insert(
                    f.path.clone(),
                    FileActivity {
                        stamp: f.stamp,
                        last_changed_at: (!first).then_some(now),
                        changes: u32::from(!first),
                    },
                );
                moved = true;
            }
        }
    }
    moved
}

/// The file tab row's order: files being written right now first, then
/// the rest with noise ([`FileKind::Demoted`]) last, each part by
/// [`importance`] at `now` (highest first), then by when the GUI last saw
/// them change, then path order ([`sorted_files`]'s) for ties, such as
/// everything already changed when the GUI connected.
pub fn tab_order<'a>(
    files: &'a [ChangedFile],
    editing: &[String],
    activity: &ActivityMap,
    now: Instant,
) -> Vec<&'a ChangedFile> {
    let mut v: Vec<(&ChangedFile, bool, bool, f32)> = sorted_files(files)
        .into_iter()
        .map(|f| {
            let act = activity.get(&f.path);
            (
                f,
                !editing.contains(&f.path),
                is_noise(&f.path),
                importance(f, act, now),
            )
        })
        .collect();
    // Stable: equal keys keep the path order.
    v.sort_by(|a, b| {
        let last = |f: &ChangedFile| {
            std::cmp::Reverse(activity.get(&f.path).and_then(|x| x.last_changed_at))
        };
        (a.1, a.2)
            .cmp(&(b.1, b.2))
            .then_with(|| b.3.total_cmp(&a.3))
            .then_with(|| last(a.0).cmp(&last(b.0)))
    });
    v.into_iter().map(|(f, ..)| f).collect()
}

/// Why a file is worth less (or more) of a look, by its path alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    /// Noise: sorted after everything else and dimmed.
    Demoted(Noise),
    /// Tests, docs, config and anything unknown.
    Neutral,
    /// Ordinary source code.
    Source,
}

/// The kinds of noise [`FileKind::Demoted`] knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Noise {
    Lockfile,
    Snapshot,
    Generated,
    Binary,
}

impl Noise {
    pub fn label(self) -> &'static str {
        match self {
            Noise::Lockfile => "lockfile",
            Noise::Snapshot => "snapshot",
            Noise::Generated => "generated",
            Noise::Binary => "binary",
        }
    }
}

/// Lockfiles, by file name (lowercase).
const LOCKFILES: &[&str] = &[
    "cargo.lock",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "bun.lockb",
    "bun.lock",
    "poetry.lock",
    "pipfile.lock",
    "uv.lock",
    "pdm.lock",
    "gemfile.lock",
    "composer.lock",
    "go.sum",
    "flake.lock",
    "mix.lock",
    "pubspec.lock",
    "podfile.lock",
    "packages.lock.json",
    "gradle.lockfile",
];

/// Directories whose contents are build output or vendored (any depth).
const GENERATED_DIRS: &[&str] = &[
    "dist",
    "target",
    "node_modules",
    ".next",
    "vendor",
    "__pycache__",
];

/// Generated files, by file-name suffix (lowercase).
const GENERATED_SUFFIXES: &[&str] = &[
    ".min.js",
    ".min.css",
    ".map",
    ".pyc",
    ".pb.go",
    "_pb2.py",
    ".g.dart",
    ".freezed.dart",
];

/// Binary files, by extension (lowercase).
const BINARY_EXTS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "bmp", "ico", "webp", "tif", "tiff", "psd", "pdf", "zip", "gz",
    "tgz", "bz2", "xz", "7z", "rar", "tar", "jar", "war", "class", "wasm", "exe", "dll", "so",
    "dylib", "a", "o", "obj", "lib", "bin", "dat", "woff", "woff2", "ttf", "otf", "eot", "mp3",
    "mp4", "wav", "ogg", "flac", "mov", "avi", "webm", "sqlite", "db", "pck", "glb", "fbx",
];

/// Source code, by extension (lowercase).
const SOURCE_EXTS: &[&str] = &[
    "rs", "js", "mjs", "cjs", "jsx", "ts", "mts", "cts", "tsx", "py", "pyi", "go", "c", "h", "cc",
    "cpp", "cxx", "hpp", "hh", "java", "kt", "kts", "scala", "swift", "m", "mm", "cs", "fs", "rb",
    "php", "lua", "dart", "ex", "exs", "erl", "hs", "ml", "clj", "zig", "nim", "jl", "r", "sh",
    "bash", "zsh", "ps1", "sql", "html", "htm", "css", "scss", "sass", "less", "vue", "svelte",
    "gd", "gdshader", "shader", "hlsl", "glsl", "wgsl", "proto",
];

/// Doc files, by extension (lowercase).
const DOC_EXTS: &[&str] = &["md", "markdown", "rst", "txt", "adoc", "org"];

/// What kind of file `path` is, by the rule tables above; first match
/// wins: noise (lockfile, snapshot, generated, binary), then tests and
/// docs (neutral), then source.
pub fn file_kind(path: &str) -> FileKind {
    let lower = path.to_lowercase();
    let (dir, name) = split_path(&lower);
    let mut dirs = dir.split('/').filter(|d| !d.is_empty());
    let ext = name.rsplit_once('.').map_or("", |(_, e)| e);
    if LOCKFILES.contains(&name) {
        return FileKind::Demoted(Noise::Lockfile);
    }
    if ext == "snap" || name.ends_with(".snap.new") || dir.split('/').any(|d| d == "__snapshots__")
    {
        return FileKind::Demoted(Noise::Snapshot);
    }
    if dirs.any(|d| GENERATED_DIRS.contains(&d))
        || GENERATED_SUFFIXES.iter().any(|s| name.ends_with(s))
        || name.contains(".generated.")
    {
        return FileKind::Demoted(Noise::Generated);
    }
    if BINARY_EXTS.contains(&ext) {
        return FileKind::Demoted(Noise::Binary);
    }
    let test = dir
        .split('/')
        .any(|d| matches!(d, "test" | "tests" | "__tests__" | "spec" | "testdata"))
        || name.starts_with("test_")
        || name.contains("_test.")
        || name.contains(".test.")
        || name.contains(".spec.");
    let doc = DOC_EXTS.contains(&ext) || dir.split('/').any(|d| d == "docs" || d == "doc");
    if !test && !doc && SOURCE_EXTS.contains(&ext) {
        FileKind::Source
    } else {
        FileKind::Neutral
    }
}

/// Whether `path` is noise: sorted last and dimmed.
pub fn is_noise(path: &str) -> bool {
    matches!(file_kind(path), FileKind::Demoted(_))
}

/// [`importance`] of a change that just happened; it halves every
/// [`RECENCY_HALF_LIFE_MINS`].
pub const RECENCY_WEIGHT: f32 = 3.0;
pub const RECENCY_HALF_LIFE_MINS: f32 = 10.0;
/// Per `ln(1 + changes)`: files the agent keeps coming back to rank higher.
pub const REWORK_WEIGHT: f32 = 1.5;
/// Per `log10(1 + additions + deletions)`: big diffs count, but a
/// 2,000-line file doesn't drown everything.
pub const CHURN_WEIGHT: f32 = 0.6;
/// Ordinary source files.
pub const SOURCE_BOOST: f32 = 1.0;
/// Lockfiles, snapshots, generated files and binaries.
pub const NOISE_PENALTY: f32 = -6.0;
/// Newly added (or untracked) files.
pub const NEW_FILE_BOOST: f32 = 0.5;

/// How much `file` is worth a look; higher first. `activity`: what the
/// GUI saw of it (`None`: nothing yet); `now`: when recency is measured.
pub fn importance(file: &ChangedFile, activity: Option<&FileActivity>, now: Instant) -> f32 {
    let recency = activity.and_then(|a| a.last_changed_at).map_or(0.0, |t| {
        let mins = now.saturating_duration_since(t).as_secs_f32() / 60.0;
        RECENCY_WEIGHT * 0.5f32.powf(mins / RECENCY_HALF_LIFE_MINS)
    });
    let rework = REWORK_WEIGHT * (activity.map_or(0, |a| a.changes) as f32).ln_1p();
    let lines = file.additions.saturating_add(file.deletions) as f32;
    let churn = CHURN_WEIGHT * lines.ln_1p() / std::f32::consts::LN_10;
    let kind = match file_kind(&file.path) {
        FileKind::Demoted(_) => NOISE_PENALTY,
        FileKind::Neutral => 0.0,
        FileKind::Source => SOURCE_BOOST,
    };
    let status = match file.status {
        FileStatus::Added | FileStatus::Untracked => NEW_FILE_BOOST,
        _ => 0.0,
    };
    recency + rework + churn + kind + status
}

/// A tab's one-line reason for its place: "edited 6×, +120 −30", with
/// the noise kind first for demoted files ("lockfile · edited once, +3").
pub fn importance_reason(file: &ChangedFile, activity: Option<&FileActivity>) -> String {
    let mut parts: Vec<String> = Vec::new();
    match activity.map_or(0, |a| a.changes) {
        0 => parts.push("changed before this view opened".into()),
        1 => parts.push("edited once".into()),
        n => parts.push(format!("edited {n}\u{d7}")),
    }
    if let Some(c) = churn_label(file.additions, file.deletions) {
        parts.push(c);
    }
    if matches!(file.status, FileStatus::Added | FileStatus::Untracked) {
        parts.push("new file".into());
    }
    let body = parts.join(", ");
    match file_kind(&file.path) {
        FileKind::Demoted(n) => format!("{} \u{b7} {body}", n.label()),
        _ => body,
    }
}

/// How many tabs, by left and right edge, aren't wholly within the
/// visible span `[left, right]` of their row (same coordinates).
pub fn clipped_tabs(left: f32, right: f32, tabs: impl IntoIterator<Item = (f32, f32)>) -> usize {
    // Sub-pixel rounding at the edges isn't clipping.
    const SLACK: f32 = 0.5;
    tabs.into_iter()
        .filter(|&(l, r)| l < left - SLACK || r > right + SLACK)
        .count()
}

/// `("src/ui", "main.rs")` for `"src/ui/main.rs"`; the dir is `""` at the
/// root. A trailing slash is ignored.
pub fn split_path(path: &str) -> (&str, &str) {
    let path = path.trim_end_matches('/');
    match path.rsplit_once('/') {
        Some((dir, name)) => (dir, name),
        None => ("", path),
    }
}

/// "+12 −3" (only the non-zero parts; `None` when both are zero).
pub fn churn_label(additions: u32, deletions: u32) -> Option<String> {
    match (additions, deletions) {
        (0, 0) => None,
        (a, 0) => Some(format!("+{a}")),
        (0, d) => Some(format!("\u{2212}{d}")),
        (a, d) => Some(format!("+{a} \u{2212}{d}")),
    }
}

/// gpui-component editor language for a file name, by extension (or a
/// few well-known names). `None`: plain text.
pub fn language_for_path(path: &str) -> Option<&'static str> {
    let (_, name) = split_path(path);
    let lower = name.to_lowercase();
    match lower.as_str() {
        "makefile" | "gnumakefile" => return Some("make"),
        "dockerfile" => return None,
        "cargo.lock" => return Some("toml"),
        _ => {}
    }
    let ext = lower.rsplit_once('.').map(|(_, e)| e)?;
    Some(match ext {
        "rs" => "rust",
        "toml" => "toml",
        "md" | "markdown" => "markdown",
        "json" | "jsonc" => "json",
        "js" | "mjs" | "cjs" | "jsx" => "javascript",
        "ts" | "mts" | "cts" => "typescript",
        "tsx" => "tsx",
        "py" | "pyi" => "python",
        "sh" | "bash" | "zsh" => "bash",
        "yml" | "yaml" => "yaml",
        "go" => "go",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" | "hh" => "cpp",
        "html" | "htm" => "html",
        "css" | "scss" => "css",
        _ => return None,
    })
}

/// Above this, text is shown without syntax highlighting.
pub const HIGHLIGHT_MAX: u64 = 1024 * 1024;
/// Above this, no preview at all.
pub const PREVIEW_MAX: u64 = 4 * 1024 * 1024;

/// How the file view shows a text file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preview {
    /// Editor with this tree-sitter language.
    Highlighted(&'static str),
    /// Editor without highlighting (unknown language, or too big for it).
    Plain,
    /// "File too large to preview".
    TooLarge,
}

/// Preview mode for a text file of `len` bytes at `path`.
pub fn preview_mode(path: &str, len: u64) -> Preview {
    if len > PREVIEW_MAX {
        Preview::TooLarge
    } else if len > HIGHLIGHT_MAX {
        Preview::Plain
    } else {
        language_for_path(path).map_or(Preview::Plain, Preview::Highlighted)
    }
}

/// Whether the file view offers a "Page" view of `path` (Markdown).
pub fn is_markdown(path: &str) -> bool {
    language_for_path(path) == Some("markdown")
}

/// Markdown `text` as a whole kit page: [`vibe_page::from_markdown`] (no
/// Claude call), then [`vibe_page::render`] in `theme`.
pub fn markdown_page(text: &str, theme: &vibe_page::Theme) -> String {
    vibe_page::render(&vibe_page::from_markdown(text), theme)
}

/// "Page" or "Source" for Markdown files, while the app runs: each file
/// keeps its own pick (by path, in any worktree), and a file not picked yet
/// opens the way the last pick went.
#[derive(Debug, Default)]
pub struct PageModes {
    by_path: HashMap<String, bool>,
    last: bool,
}

impl PageModes {
    /// Whether `path` opens as a page.
    pub fn shows_page(&self, path: &str) -> bool {
        is_markdown(path) && self.by_path.get(path).copied().unwrap_or(self.last)
    }

    /// `path` was switched to "Page" (`true`) or "Source".
    pub fn set(&mut self, path: &str, page: bool) {
        self.by_path.insert(path.to_string(), page);
        self.last = page;
    }
}

/// "binary file, 1.5 KB" style size text.
pub fn size_label(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} bytes")
    } else if b < KB * KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{:.1} MB", b / (KB * KB))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn file(path: &str, status: FileStatus) -> ChangedFile {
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
    fn status_letters() {
        assert_eq!(file_status(&FileStatus::Added).0, 'A');
        assert_eq!(file_status(&FileStatus::Modified).0, 'M');
        assert_eq!(file_status(&FileStatus::Deleted).0, 'D');
        assert_eq!(
            file_status(&FileStatus::Renamed { from: "a".into() }),
            ('R', FileTone::Renamed)
        );
        assert_eq!(
            file_status(&FileStatus::Untracked),
            ('U', FileTone::Untracked)
        );
    }

    #[test]
    fn files_sorted_by_path_case_insensitively() {
        let files = vec![
            file("src/main.rs", FileStatus::Modified),
            file("README.md", FileStatus::Modified),
            file("newfile.txt", FileStatus::Untracked),
            file("Src/x.rs", FileStatus::Added),
        ];
        let order: Vec<_> = sorted_files(&files)
            .iter()
            .map(|f| f.path.as_str())
            .collect();
        assert_eq!(
            order,
            ["newfile.txt", "README.md", "src/main.rs", "Src/x.rs"]
        );
    }

    fn stamped(path: &str, stamp: u64) -> ChangedFile {
        ChangedFile {
            stamp,
            ..file(path, FileStatus::Modified)
        }
    }

    #[test]
    fn activity_first_listing_has_no_change_time() {
        let now = Instant::now();
        let mut act = ActivityMap::new();
        assert!(record_activity(&mut act, &[stamped("a", 1)], true, now));
        assert_eq!(
            act["a"],
            FileActivity {
                stamp: 1,
                last_changed_at: None,
                changes: 0
            }
        );
    }

    #[test]
    fn activity_counts_stamp_changes_and_new_files() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);
        let t2 = t0 + Duration::from_secs(2);
        let mut act = ActivityMap::new();
        record_activity(&mut act, &[stamped("a", 1)], true, t0);
        // Same list again: nothing moved.
        assert!(!record_activity(&mut act, &[stamped("a", 1)], false, t1));
        assert_eq!(act["a"].changes, 0);
        // A new file appears.
        assert!(record_activity(
            &mut act,
            &[stamped("a", 1), stamped("b", 5)],
            false,
            t1
        ));
        assert_eq!(act["b"].last_changed_at, Some(t1));
        assert_eq!(act["b"].changes, 1);
        // `a` is written twice.
        record_activity(&mut act, &[stamped("a", 2), stamped("b", 5)], false, t1);
        assert!(record_activity(
            &mut act,
            &[stamped("a", 3), stamped("b", 5)],
            false,
            t2
        ));
        assert_eq!(act["a"].changes, 2);
        assert_eq!(act["a"].last_changed_at, Some(t2));
        assert_eq!(act["b"].changes, 1);
        // `b` is reverted: dropped.
        assert!(record_activity(&mut act, &[stamped("a", 3)], false, t2));
        assert!(!act.contains_key("b"));
    }

    fn order<'a>(files: &'a [ChangedFile], editing: &[&str], act: &ActivityMap) -> Vec<&'a str> {
        let editing: Vec<String> = editing.iter().map(|s| s.to_string()).collect();
        tab_order(files, &editing, act, Instant::now())
            .iter()
            .map(|f| f.path.as_str())
            .collect()
    }

    #[test]
    fn tab_order_without_activity_is_path_order() {
        let files = vec![stamped("b.rs", 1), stamped("A.rs", 1), stamped("c.rs", 1)];
        let mut act = ActivityMap::new();
        record_activity(&mut act, &files, true, Instant::now());
        assert_eq!(order(&files, &[], &act), ["A.rs", "b.rs", "c.rs"]);
        assert_eq!(
            order(&files, &[], &ActivityMap::new()),
            ["A.rs", "b.rs", "c.rs"]
        );
    }

    #[test]
    fn tab_order_recent_first_then_path() {
        let t0 = Instant::now();
        let files = vec![
            stamped("a", 1),
            stamped("b", 1),
            stamped("c", 1),
            stamped("d", 1),
        ];
        let mut act = ActivityMap::new();
        record_activity(&mut act, &files, true, t0);
        let files = vec![
            stamped("a", 1),
            stamped("b", 2),
            stamped("c", 1),
            stamped("d", 1),
        ];
        record_activity(&mut act, &files, false, t0 + Duration::from_secs(1));
        let files = vec![
            stamped("a", 1),
            stamped("b", 2),
            stamped("c", 1),
            stamped("d", 2),
        ];
        record_activity(&mut act, &files, false, t0 + Duration::from_secs(2));
        assert_eq!(order(&files, &[], &act), ["d", "b", "a", "c"]);
    }

    #[test]
    fn tab_order_editing_first() {
        let t0 = Instant::now();
        let files = vec![stamped("a", 1), stamped("b", 1), stamped("c", 1)];
        let mut act = ActivityMap::new();
        record_activity(&mut act, &files, true, t0);
        let files = vec![stamped("a", 1), stamped("b", 1), stamped("c", 2)];
        record_activity(&mut act, &files, false, t0 + Duration::from_secs(1));
        // `b` is being written: before the newer `c`.
        assert_eq!(order(&files, &["b"], &act), ["b", "c", "a"]);
        // Two being written: recency between them.
        assert_eq!(order(&files, &["b", "c"], &act), ["c", "b", "a"]);
    }

    #[test]
    fn tab_order_ties_are_stable() {
        let t = Instant::now();
        let files = vec![stamped("z", 1), stamped("m", 1), stamped("a", 1)];
        let mut act = ActivityMap::new();
        // All three appear together after the first listing: same time.
        record_activity(&mut act, &[], true, t);
        record_activity(&mut act, &files, false, t);
        for _ in 0..3 {
            assert_eq!(order(&files, &[], &act), ["a", "m", "z"]);
        }
    }

    fn churned(path: &str, stamp: u64, additions: u32, deletions: u32) -> ChangedFile {
        ChangedFile {
            additions,
            deletions,
            ..stamped(path, stamp)
        }
    }

    #[test]
    fn file_kinds() {
        use FileKind::*;
        for p in [
            "Cargo.lock",
            "apps/web/package-lock.json",
            "yarn.lock",
            "pnpm-lock.yaml",
            "poetry.lock",
            "go.sum",
        ] {
            assert_eq!(file_kind(p), Demoted(Noise::Lockfile), "{p}");
        }
        for p in [
            "src/snapshots/a__b.snap",
            "x.snap.new",
            "web/__snapshots__/a.js",
        ] {
            assert_eq!(file_kind(p), Demoted(Noise::Snapshot), "{p}");
        }
        for p in [
            "web/app.min.js",
            "dist/index.js",
            "target/debug/x.rs",
            "web/node_modules/a/b.js",
            "src/api.generated.ts",
            "app.js.map",
        ] {
            assert_eq!(file_kind(p), Demoted(Noise::Generated), "{p}");
        }
        for p in ["assets/logo.PNG", "lib.wasm", "font.woff2"] {
            assert_eq!(file_kind(p), Demoted(Noise::Binary), "{p}");
        }
        for p in [
            "README.md",
            "docs/guide.rs",
            "tests/backend.rs",
            "src/a_test.go",
            "web/a.test.ts",
            "test_x.py",
            "Cargo.toml",
            "LICENSE",
        ] {
            assert_eq!(file_kind(p), Neutral, "{p}");
        }
        for p in ["src/main.rs", "web/App.tsx", "x.py", "scripts/run.sh"] {
            assert_eq!(file_kind(p), Source, "{p}");
        }
    }

    #[test]
    fn lockfile_sinks_below_a_small_source_edit() {
        let t0 = Instant::now();
        let files = vec![stamped("src/lib.rs", 1), stamped("Cargo.lock", 1)];
        let mut act = ActivityMap::new();
        record_activity(&mut act, &files, true, t0);
        // A one-line source edit, then a big, newer lockfile bump, twice.
        let files = vec![
            churned("src/lib.rs", 2, 1, 0),
            churned("Cargo.lock", 1, 0, 0),
        ];
        record_activity(&mut act, &files, false, t0 + Duration::from_secs(60));
        let files = vec![
            churned("src/lib.rs", 2, 1, 0),
            churned("Cargo.lock", 2, 900, 1200),
        ];
        record_activity(&mut act, &files, false, t0 + Duration::from_secs(1200));
        let files = vec![
            churned("src/lib.rs", 2, 1, 0),
            churned("Cargo.lock", 3, 900, 1200),
        ];
        let now = t0 + Duration::from_secs(1260);
        record_activity(&mut act, &files, false, now);
        assert!(
            importance(&files[1], act.get("Cargo.lock"), now)
                < importance(&files[0], act.get("src/lib.rs"), now)
        );
        assert_eq!(
            tab_order(&files, &[], &act, now)
                .iter()
                .map(|f| f.path.as_str())
                .collect::<Vec<_>>(),
            ["src/lib.rs", "Cargo.lock"]
        );
    }

    #[test]
    fn rework_beats_a_single_edit_at_the_same_recency() {
        let t = Instant::now();
        let once = FileActivity {
            stamp: 1,
            last_changed_at: Some(t),
            changes: 1,
        };
        let six = FileActivity {
            changes: 6,
            ..once.clone()
        };
        let a = churned("src/a.rs", 1, 10, 2);
        let b = churned("src/b.rs", 1, 10, 2);
        let now = t + Duration::from_secs(120);
        assert!(importance(&a, Some(&six), now) > importance(&b, Some(&once), now));
        let act: ActivityMap = [
            ("src/a.rs".to_string(), six),
            ("src/b.rs".to_string(), once),
        ]
        .into_iter()
        .collect();
        let files = vec![b, a];
        assert_eq!(
            tab_order(&files, &[], &act, now)
                .iter()
                .map(|f| f.path.as_str())
                .collect::<Vec<_>>(),
            ["src/a.rs", "src/b.rs"]
        );
    }

    #[test]
    fn editing_pins_first_even_for_noise() {
        let t = Instant::now();
        let files = vec![
            churned("src/main.rs", 1, 300, 40),
            churned("Cargo.lock", 1, 2, 2),
            churned("README.md", 1, 5, 0),
        ];
        let mut act = ActivityMap::new();
        record_activity(&mut act, &[], true, t);
        record_activity(&mut act, &files, false, t);
        let order = |editing: &[String]| -> Vec<String> {
            tab_order(&files, editing, &act, t)
                .iter()
                .map(|f| f.path.clone())
                .collect()
        };
        assert_eq!(order(&[]), ["src/main.rs", "README.md", "Cargo.lock"]);
        assert_eq!(
            order(&["README.md".into()]),
            ["README.md", "src/main.rs", "Cargo.lock"]
        );
        assert_eq!(
            order(&["Cargo.lock".into()]),
            ["Cargo.lock", "src/main.rs", "README.md"]
        );
    }

    #[test]
    fn new_files_get_a_boost() {
        let a = ChangedFile {
            status: FileStatus::Added,
            ..stamped("src/new.rs", 1)
        };
        let m = stamped("src/old.rs", 1);
        let now = Instant::now();
        assert!(importance(&a, None, now) > importance(&m, None, now));
    }

    #[test]
    fn reasons() {
        let act = |changes| FileActivity {
            stamp: 1,
            last_changed_at: None,
            changes,
        };
        assert_eq!(
            importance_reason(&churned("src/a.rs", 1, 120, 30), Some(&act(6))),
            "edited 6\u{d7}, +120 \u{2212}30"
        );
        assert_eq!(
            importance_reason(&churned("Cargo.lock", 1, 3, 0), Some(&act(1))),
            "lockfile \u{b7} edited once, +3"
        );
        let added = ChangedFile {
            status: FileStatus::Untracked,
            ..stamped("x.rs", 1)
        };
        assert_eq!(
            importance_reason(&added, None),
            "changed before this view opened, new file"
        );
    }

    #[test]
    fn clipped_tab_counts() {
        let tabs = [(0.0, 50.0), (52.0, 100.0), (102.0, 150.0), (152.0, 200.0)];
        // All shown.
        assert_eq!(clipped_tabs(0.0, 200.0, tabs), 0);
        // The last one cut in half, and one past the end.
        assert_eq!(clipped_tabs(0.0, 120.0, tabs), 2);
        // Scrolled right: the first one is cut on the left.
        assert_eq!(clipped_tabs(20.0, 200.0, tabs), 1);
        // Rounding at the edge.
        assert_eq!(clipped_tabs(0.0, 199.7, tabs), 0);
        assert_eq!(clipped_tabs(0.0, 100.0, std::iter::empty()), 0);
    }

    #[test]
    fn split_paths() {
        assert_eq!(split_path("src/ui/main.rs"), ("src/ui", "main.rs"));
        assert_eq!(split_path("main.rs"), ("", "main.rs"));
        assert_eq!(split_path("src/dir/"), ("src", "dir"));
    }

    #[test]
    fn churn() {
        assert_eq!(churn_label(0, 0), None);
        assert_eq!(churn_label(3, 0).as_deref(), Some("+3"));
        assert_eq!(churn_label(0, 2).as_deref(), Some("\u{2212}2"));
        assert_eq!(churn_label(12, 3).as_deref(), Some("+12 \u{2212}3"));
    }

    #[test]
    fn languages_by_extension() {
        assert_eq!(language_for_path("src/main.rs"), Some("rust"));
        assert_eq!(language_for_path("Cargo.toml"), Some("toml"));
        assert_eq!(language_for_path("Cargo.lock"), Some("toml"));
        assert_eq!(language_for_path("docs/README.MD"), Some("markdown"));
        assert_eq!(language_for_path("a/b/app.tsx"), Some("tsx"));
        assert_eq!(language_for_path("Makefile"), Some("make"));
        assert_eq!(language_for_path("notes.txt"), None);
        assert_eq!(language_for_path("LICENSE"), None);
        assert_eq!(language_for_path(".bashrc"), None);
    }

    #[test]
    fn markdown_files_get_a_page() {
        for p in ["README.md", "docs/Guide.MD", "a/b/notes.markdown"] {
            assert!(is_markdown(p), "{p}");
        }
        for p in ["main.rs", "md", "README", "page.html", "x.mdx.rs"] {
            assert!(!is_markdown(p), "{p}");
        }
    }

    #[test]
    fn page_modes_are_remembered_per_file_then_follow_the_last_pick() {
        let mut m = PageModes::default();
        // Source until picked.
        assert!(!m.shows_page("README.md"));
        m.set("README.md", true);
        assert!(m.shows_page("README.md"));
        // A file not picked yet follows the last pick...
        assert!(m.shows_page("docs/a.md"));
        m.set("docs/a.md", false);
        assert!(!m.shows_page("docs/a.md"));
        assert!(!m.shows_page("docs/b.md"));
        // ...a picked one keeps its own.
        assert!(m.shows_page("README.md"));
        // Never for files that aren't Markdown.
        m.set("main.rs", true);
        assert!(!m.shows_page("main.rs"));
    }

    #[test]
    fn markdown_pages_have_kit_tables_and_callouts() {
        let md = "# Title\n\n> [!WARNING]\n> Careful.\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n\
                  <script>alert(1)</script>\n";
        let page = markdown_page(md, &vibe_page::Theme::dark());
        assert!(page.starts_with("<!DOCTYPE html>"));
        assert!(page.contains("<table"));
        assert!(page.contains("Careful."));
        assert!(page.contains("<v-callout tone=\"warn\""));
        // The kit's sanitizer drops the raw script.
        assert!(!page.contains("alert(1)"));
    }

    #[test]
    fn preview_modes_by_size() {
        assert_eq!(preview_mode("a.rs", 10), Preview::Highlighted("rust"));
        assert_eq!(preview_mode("a.txt", 10), Preview::Plain);
        assert_eq!(
            preview_mode("a.rs", HIGHLIGHT_MAX),
            Preview::Highlighted("rust")
        );
        assert_eq!(preview_mode("a.rs", HIGHLIGHT_MAX + 1), Preview::Plain);
        assert_eq!(preview_mode("a.rs", PREVIEW_MAX), Preview::Plain);
        assert_eq!(preview_mode("a.rs", PREVIEW_MAX + 1), Preview::TooLarge);
    }

    #[test]
    fn sizes() {
        assert_eq!(size_label(0), "0 bytes");
        assert_eq!(size_label(1023), "1023 bytes");
        assert_eq!(size_label(1536), "1.5 KB");
        assert_eq!(size_label(3 * 1024 * 1024), "3.0 MB");
    }
}
