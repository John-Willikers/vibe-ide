//! Changed-file tabs and the read-only file view: status letters, ordering,
//! path splitting, editor language by extension, binary/size labels.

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
