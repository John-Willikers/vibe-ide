//! The file editor's GUI-free rules: names for new and renamed paths,
//! where open tabs go when a folder moves, and the snippets "Send to chat"
//! and "Send to console" make of a selection.

use crate::logic::explorer::join;
use crate::logic::files::language_for_path;

/// Lowercase hex sha256 of `bytes`: what `WriteFile.expected_sha` holds.
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A name typed for a new or renamed file or folder, trimmed. Nested
/// paths ("src/new.rs") are fine for a new entry (`nested`); a rename
/// takes a plain name.
pub fn validate_name(name: &str, nested: bool) -> Result<String, String> {
    let name = name.trim().trim_matches('/');
    if name.is_empty() {
        return Err("Type a name.".into());
    }
    if name.contains('\\') || (!nested && name.contains('/')) {
        return Err("A name can't contain slashes.".into());
    }
    for part in name.split('/') {
        match part {
            "" => return Err("A name can't contain empty folders (\"//\").".into()),
            "." | ".." => return Err(format!("\"{part}\" isn't a valid name.")),
            ".git" => return Err("Vibe IDE doesn't touch .git.".into()),
            _ => {}
        }
        if part.chars().any(char::is_control) {
            return Err("A name can't contain control characters.".into());
        }
    }
    Ok(name.to_string())
}

/// The folder holding `path` (`""`: the root).
pub fn parent_dir(path: &str) -> &str {
    path.rfind('/').map_or("", |i| &path[..i])
}

/// The last component of `path`.
pub fn file_name(path: &str) -> &str {
    path.rfind('/').map_or(path, |i| &path[i + 1..])
}

/// `path` renamed to `new_name` in the same folder.
pub fn renamed(path: &str, new_name: &str) -> String {
    join(parent_dir(path), new_name)
}

/// `path` is `dir` or below it.
pub fn is_under(path: &str, dir: &str) -> bool {
    path == dir
        || path
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Where `path` went when `from` was renamed to `to` (`None`: unaffected).
pub fn moved(path: &str, from: &str, to: &str) -> Option<String> {
    if !is_under(path, from) {
        return None;
    }
    Some(format!("{to}{}", &path[from.len()..]))
}

/// 1-based first and last line of the bytes `range` of `text`. A
/// selection ending right after a newline doesn't count the next line.
pub fn line_span(text: &str, range: std::ops::Range<usize>) -> (usize, usize) {
    let start = range.start.min(text.len());
    let mut end = range.end.clamp(start, text.len());
    if end > start && text.as_bytes()[end - 1] == b'\n' {
        end -= 1;
    }
    let line_at = |at: usize| {
        text.as_bytes()[..at]
            .iter()
            .filter(|b| **b == b'\n')
            .count()
            + 1
    };
    (line_at(start), line_at(end))
}

/// A keystroke that would change text (typing, Backspace, Delete, Enter,
/// Tab): in a read-only master file it offers a session instead. Chords
/// (`chord`: Ctrl, Alt, Cmd or Fn held) are shortcuts, not typing.
pub fn is_edit_key(key: &str, has_char: bool, chord: bool) -> bool {
    !chord && (has_char || matches!(key, "backspace" | "delete" | "enter" | "tab"))
}

/// What "Send to chat" inserts for the selection `range` of `path` (as
/// `label`, e.g. a path the agent can open): a reference line and the
/// code in a fence, or just the reference when nothing is selected.
pub fn chat_snippet(label: &str, path: &str, text: &str, range: std::ops::Range<usize>) -> String {
    let selected = text.get(range.clone()).unwrap_or_default();
    if selected.trim().is_empty() {
        return format!("`{label}`");
    }
    let (first, last) = line_span(text, range);
    let lines = if first == last {
        format!("{first}")
    } else {
        format!("{first}-{last}")
    };
    let lang = fence_lang(path);
    let body = selected.strip_suffix('\n').unwrap_or(selected);
    let fence = fence_for(body);
    format!("`{label}:{lines}`\n{fence}{lang}\n{body}\n{fence}")
}

/// The info string for a code fence of `path` ("rust", "ts"...; `""`).
fn fence_lang(path: &str) -> &'static str {
    match language_for_path(path) {
        Some("typescript") => "ts",
        Some("javascript") => "js",
        Some(lang) => lang,
        None => "",
    }
}

/// A backtick fence longer than any run of backticks in `body`.
fn fence_for(body: &str) -> String {
    let longest = body.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    "`".repeat(longest.max(2) + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha_is_lowercase_hex() {
        assert_eq!(
            sha256_hex(b"one"),
            "7692c3ad3540bb803c020b3aee66cd8887123234ea0c6e7143c0add73ff431ed"
        );
    }

    #[test]
    fn names() {
        assert_eq!(validate_name("  a.rs ", false), Ok("a.rs".into()));
        assert_eq!(validate_name("src/new.rs", true), Ok("src/new.rs".into()));
        assert_eq!(validate_name("/docs/", true), Ok("docs".into()));
        assert!(validate_name("src/new.rs", false).is_err());
        for bad in [
            "", "  ", ".", "..", "a/../b", ".git", "x/.git/y", "a//b", "a\\b", "a\nb",
        ] {
            assert!(validate_name(bad, true).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn paths() {
        assert_eq!(parent_dir("src/a/b.rs"), "src/a");
        assert_eq!(parent_dir("top.rs"), "");
        assert_eq!(file_name("src/a/b.rs"), "b.rs");
        assert_eq!(file_name("top.rs"), "top.rs");
        assert_eq!(renamed("src/a.rs", "b.rs"), "src/b.rs");
        assert_eq!(renamed("a.rs", "b.rs"), "b.rs");
        assert!(is_under("src/a.rs", "src"));
        assert!(is_under("src", "src"));
        assert!(!is_under("srcx/a.rs", "src"));
        assert_eq!(moved("src/a/b.rs", "src/a", "lib"), Some("lib/b.rs".into()));
        assert_eq!(moved("src/a", "src/a", "lib"), Some("lib".into()));
        assert_eq!(moved("src/ab", "src/a", "lib"), None);
    }

    #[test]
    fn edit_keys() {
        assert!(is_edit_key("a", true, false));
        assert!(is_edit_key("backspace", false, false));
        assert!(is_edit_key("enter", false, false));
        assert!(!is_edit_key("c", true, true), "Ctrl+C copies");
        assert!(!is_edit_key("up", false, false));
        assert!(!is_edit_key("pageDown", false, false));
    }

    #[test]
    fn line_spans() {
        let t = "one\ntwo\nthree\n";
        assert_eq!(line_span(t, 0..3), (1, 1));
        assert_eq!(line_span(t, 0..4), (1, 1), "the newline ends line 1");
        assert_eq!(line_span(t, 4..13), (2, 3));
        assert_eq!(line_span(t, 5..5), (2, 2));
        assert_eq!(line_span(t, 8..99), (3, 3));
    }

    #[test]
    fn snippets() {
        let t = "fn a() {}\nfn b() {}\n";
        assert_eq!(
            chat_snippet("src/x.rs", "src/x.rs", t, 0..20),
            "`src/x.rs:1-2`\n```rust\nfn a() {}\nfn b() {}\n```"
        );
        assert_eq!(
            chat_snippet("/abs/x.rs", "x.rs", t, 10..13),
            "`/abs/x.rs:2`\n```rust\nfn \n```"
        );
        assert_eq!(chat_snippet("x.rs", "x.rs", t, 3..3), "`x.rs`");
        // A fence inside the code gets a longer fence around it.
        let md = "text\n```sh\nls\n```\n";
        assert_eq!(
            chat_snippet("a.md", "a.md", md, 0..md.len()),
            format!("`a.md:1-4`\n````markdown\n{}\n````", md.trim_end())
        );
        assert_eq!(
            chat_snippet("notes", "notes", "all:\n", 0..4),
            "`notes:1`\n```\nall:\n```"
        );
    }
}
