//! An issue body's task lists, for a session's live plan: the `- [ ]` /
//! `- [x]` lines under `## Tasks` (the whole body's when it has no such
//! section, as a note has) and under `## Found along the way`, with their
//! nesting. The writers flip one box or append one line and leave every
//! other byte of the body alone (line endings, the plan marker, text
//! edited on GitHub meanwhile).

use crate::body::{MARKER_START, fenced};

/// Heading of the task list.
pub const TASKS_HEADING: &str = "Tasks";
/// Heading of the side tasks found while working.
pub const FOUND_HEADING: &str = "Found along the way";

/// Which list an item is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum List {
    Tasks,
    Found,
}

/// One checkbox line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// The text after the box (inline Markdown), trimmed.
    pub text: String,
    pub done: bool,
    /// Nesting within its list: 0 for top-level items.
    pub depth: u32,
    /// Byte offset of the character inside the brackets.
    mark: usize,
    /// Byte offset just past the line (its line ending included).
    line_end: usize,
}

/// A body's two lists.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Checklist {
    pub tasks: Vec<Item>,
    pub found: Vec<Item>,
    /// Byte offset just past the `## Found along the way` heading line.
    found_heading_end: Option<usize>,
}

impl Checklist {
    pub fn list(&self, list: List) -> &[Item] {
        match list {
            List::Tasks => &self.tasks,
            List::Found => &self.found,
        }
    }
}

/// Where a line sits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    /// Before any heading, or under a heading of no interest.
    Other,
    Tasks,
    Found,
}

/// Read the body's task lists.
pub fn parse(body: &str) -> Checklist {
    let lines = split_lines(body);
    let text: Vec<&str> = lines.iter().map(|l| l.text).collect();
    let inside = fenced(&text);
    // Headings outside code blocks: (line index, level, title).
    let heading = |i: usize| (!inside[i]).then(|| heading_of(text[i])).flatten();
    let has_tasks = (0..lines.len()).any(|i| {
        heading(i).is_some_and(|(level, t)| level == 2 && t.eq_ignore_ascii_case(TASKS_HEADING))
    });
    let mut out = Checklist::default();
    let mut section = Section::Other;
    // Indents of the open items above, per list (for nesting).
    let mut stack: Vec<usize> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if let Some((level, title)) = heading(i) {
            // Sub-headings stay in their section.
            if level <= 2 {
                section = if title.eq_ignore_ascii_case(FOUND_HEADING) {
                    out.found_heading_end = Some(line.end);
                    Section::Found
                } else if level == 2 && title.eq_ignore_ascii_case(TASKS_HEADING) {
                    Section::Tasks
                } else {
                    Section::Other
                };
                stack.clear();
            }
            continue;
        }
        if inside[i] {
            continue;
        }
        let list = match section {
            Section::Found => List::Found,
            Section::Tasks => List::Tasks,
            Section::Other if !has_tasks => List::Tasks,
            Section::Other => continue,
        };
        let Some((indent, mark, done, rest)) = checkbox(line.text) else {
            continue;
        };
        while stack.last().is_some_and(|top| *top >= indent) {
            stack.pop();
        }
        let item = Item {
            text: rest.trim().to_string(),
            done,
            depth: stack.len() as u32,
            mark: line.start + mark,
            line_end: line.end,
        };
        stack.push(indent);
        match list {
            List::Tasks => out.tasks.push(item),
            List::Found => out.found.push(item),
        }
    }
    out
}

/// Tick (`done`) or untick item `index` of `list`: the body with only
/// that box changed, or `None` when there is no such item. A box already
/// in the wanted state is left as it is (an `X` stays an `X`).
pub fn set_done(body: &str, list: List, index: usize, done: bool) -> Option<String> {
    let parsed = parse(body);
    let item = parsed.list(list).get(index)?;
    if item.done == done {
        return Some(body.to_string());
    }
    let mut out = String::with_capacity(body.len());
    out.push_str(&body[..item.mark]);
    out.push(if done { 'x' } else { ' ' });
    out.push_str(&body[item.mark + 1..]);
    Some(out)
}

/// Append `- [ ] text` (`- [x]` when `done`) to the "Found along the way"
/// list: after its last item, or under its heading; without the section,
/// a new one at the end of the body, before the plan marker. `text` is
/// made one line. Returns the new body and the new item's index in
/// [`Checklist::found`].
pub fn add_found(body: &str, text: &str, done: bool) -> (String, usize) {
    let text = one_line(text);
    let eol = if body.contains("\r\n") { "\r\n" } else { "\n" };
    let line = format!("- [{}] {text}", if done { 'x' } else { ' ' });
    let parsed = parse(body);
    let index = parsed.found.len();
    let at = parsed
        .found
        .last()
        .map(|i| i.line_end)
        .or(parsed.found_heading_end);
    if let Some(at) = at {
        let mut out = String::with_capacity(body.len() + line.len() + 4);
        out.push_str(&body[..at]);
        if !out.ends_with('\n') {
            out.push_str(eol);
        }
        out.push_str(&line);
        out.push_str(eol);
        out.push_str(&body[at..]);
        return (out, index);
    }
    // A new section, before the marker (which stays last).
    let split = marker_start(body).unwrap_or(body.len());
    let (before, after) = body.split_at(split);
    let mut out = String::with_capacity(body.len() + line.len() + 40);
    out.push_str(before);
    if !out.is_empty() && !out.ends_with('\n') {
        out.push_str(eol);
    }
    if !out.is_empty() && !out.ends_with(&format!("{eol}{eol}")) {
        out.push_str(eol);
    }
    out.push_str(&format!("## {FOUND_HEADING}{eol}{eol}{line}{eol}"));
    if !after.is_empty() {
        out.push_str(eol);
        out.push_str(after);
    }
    (out, index)
}

/// `text` on one line, its whitespace runs (newlines included) made single
/// spaces.
pub fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Where the marker's line starts, when the body has one.
fn marker_start(body: &str) -> Option<usize> {
    let at = body.rfind(MARKER_START)?;
    Some(body[..at].rfind('\n').map_or(0, |n| n + 1))
}

/// A line of the body: its text (without the line ending) and where it
/// starts and ends (ending included) in bytes.
struct Line<'a> {
    text: &'a str,
    start: usize,
    end: usize,
}

fn split_lines(body: &str) -> Vec<Line<'_>> {
    let mut out = Vec::new();
    let mut start = 0;
    for raw in body.split_inclusive('\n') {
        let end = start + raw.len();
        let text = raw.strip_suffix('\n').unwrap_or(raw);
        let text = text.strip_suffix('\r').unwrap_or(text);
        out.push(Line { text, start, end });
        start = end;
    }
    out
}

/// `(level, title)` of an ATX heading (`## Tasks`, `## Tasks ##`).
fn heading_of(line: &str) -> Option<(usize, &str)> {
    let t = line.trim_start_matches(' ');
    if line.len() - t.len() > 3 {
        return None;
    }
    let level = t.chars().take_while(|c| *c == '#').count();
    if !(1..=6).contains(&level) {
        return None;
    }
    let rest = &t[level..];
    if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
        return None;
    }
    Some((level, rest.trim().trim_end_matches('#').trim()))
}

/// A checkbox list item: its indent (columns, a tab counting 4), the byte
/// offset of the box's mark in the line, whether it is ticked, and the
/// text after the box.
fn checkbox(line: &str) -> Option<(usize, usize, bool, &str)> {
    let mut indent = 0;
    let mut i = 0;
    for b in line.bytes() {
        match b {
            b' ' => indent += 1,
            b'\t' => indent += 4 - indent % 4,
            _ => break,
        }
        i += 1;
    }
    let rest = &line[i..];
    let bullet = rest.bytes().next()?;
    if !matches!(bullet, b'-' | b'*' | b'+') {
        return None;
    }
    let after = &rest[1..];
    let spaced = after.trim_start_matches([' ', '\t']);
    if spaced.len() == after.len() {
        return None;
    }
    let b = spaced.as_bytes();
    if b.len() < 3 || b[0] != b'[' || b[2] != b']' {
        return None;
    }
    let done = match b[1] {
        b' ' => false,
        b'x' | b'X' => true,
        _ => return None,
    };
    let text = &spaced[3..];
    if !text.is_empty() && !text.starts_with([' ', '\t']) {
        return None;
    }
    let mark = line.len() - spaced.len() + 1;
    Some((indent, mark, done, text))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(items: &[Item]) -> Vec<(&str, bool, u32)> {
        items
            .iter()
            .map(|i| (i.text.as_str(), i.done, i.depth))
            .collect()
    }

    const FEATURE: &str = "## Why\nBecause.\n\n- [ ] not a task (outside Tasks)\n\n## Tasks\n- [ ] One\n  - [x] One a\n    * [ ] One a i\n  - [ ] One b\n* [X] Two `code`\n+ [ ] Three\n- plain bullet\n-[ ] no space\n- [y] odd box\n- [ ]\n\n```\n- [ ] in a fence\n```\n\n## Done when\n- [ ] not a task either\n\n## Found along the way\n\n- [x] Fixed a typo\n\n<!-- vibe:plan thread=t1 draft=d2 -->";

    #[test]
    fn reads_tasks_and_found_with_nesting() {
        let c = parse(FEATURE);
        assert_eq!(
            texts(&c.tasks),
            [
                ("One", false, 0),
                ("One a", true, 1),
                ("One a i", false, 2),
                ("One b", false, 1),
                ("Two `code`", true, 0),
                ("Three", false, 0),
                ("", false, 0),
            ]
        );
        assert_eq!(texts(&c.found), [("Fixed a typo", true, 0)]);
    }

    #[test]
    fn a_note_without_tasks_uses_the_whole_body() {
        let c = parse("Do it.\n\n- [ ] a\n- [x] b\n\n## Found along the way\n- [ ] c\n");
        assert_eq!(texts(&c.tasks), [("a", false, 0), ("b", true, 0)]);
        assert_eq!(texts(&c.found), [("c", false, 0)]);
        assert_eq!(parse("").tasks, []);
        assert_eq!(parse("Just text.").tasks, []);
    }

    #[test]
    fn four_space_and_tab_nesting() {
        let c = parse("## Tasks\n- [ ] a\n    - [ ] b\n\t\t- [ ] c\n    - [ ] d\n");
        let depths: Vec<u32> = c.tasks.iter().map(|i| i.depth).collect();
        assert_eq!(depths, [0, 1, 2, 1]);
    }

    #[test]
    fn ticking_changes_one_byte() {
        let out = set_done(FEATURE, List::Tasks, 2, true).unwrap();
        assert_eq!(out.len(), FEATURE.len());
        assert_eq!(out.replace("* [x] One a i", "* [ ] One a i"), FEATURE);
        assert_eq!(parse(&out).tasks[2].done, true);
        // Unticking; an X already ticked stays as it is.
        let out = set_done(FEATURE, List::Tasks, 1, false).unwrap();
        assert!(out.contains("  - [ ] One a\n"));
        assert_eq!(set_done(FEATURE, List::Tasks, 4, true).unwrap(), FEATURE);
        let out = set_done(FEATURE, List::Found, 0, false).unwrap();
        assert!(out.contains("- [ ] Fixed a typo"));
        assert_eq!(set_done(FEATURE, List::Tasks, 99, true), None);
        assert_eq!(set_done(FEATURE, List::Found, 1, true), None);
    }

    #[test]
    fn crlf_bodies_keep_their_line_endings() {
        let body = "## Tasks\r\n- [ ] a\r\n- [ ] b\r\n\r\n<!-- vibe:plan thread=t draft=d1 -->";
        let c = parse(body);
        assert_eq!(texts(&c.tasks), [("a", false, 0), ("b", false, 0)]);
        let out = set_done(body, List::Tasks, 1, true).unwrap();
        assert_eq!(out, body.replace("- [ ] b", "- [x] b"));
        let (out, i) = add_found(body, "side\nthing", false);
        assert_eq!(i, 0);
        assert_eq!(
            out,
            "## Tasks\r\n- [ ] a\r\n- [ ] b\r\n\r\n## Found along the way\r\n\r\n- [ ] side thing\r\n\r\n<!-- vibe:plan thread=t draft=d1 -->"
        );
        assert!(!out.replace("\r\n", "").contains('\n'), "no bare LF");
    }

    #[test]
    fn found_section_is_created_before_the_marker() {
        let body = "Do it.\n\n<!-- vibe:plan thread=t1 draft=d2 -->";
        let (out, i) = add_found(body, "  Fix the  typo ", true);
        assert_eq!(i, 0);
        assert_eq!(
            out,
            "Do it.\n\n## Found along the way\n\n- [x] Fix the typo\n\n<!-- vibe:plan thread=t1 draft=d2 -->"
        );
        assert_eq!(
            vibe_plan_marker(&out),
            Some(("t1".to_string(), "d2".to_string()))
        );
        // A note's own task list doesn't take the found task.
        let c = parse(&out);
        assert_eq!(c.tasks, []);
        assert_eq!(texts(&c.found), [("Fix the typo", true, 0)]);
        // No marker, no trailing newline; an empty body.
        let (out, _) = add_found("Text", "a", false);
        assert_eq!(out, "Text\n\n## Found along the way\n\n- [ ] a\n");
        let (out, _) = add_found("", "a", false);
        assert_eq!(out, "## Found along the way\n\n- [ ] a\n");
    }

    #[test]
    fn found_tasks_append_after_the_last_one() {
        let (out, i) = add_found(FEATURE, "Second", false);
        assert_eq!(i, 1);
        assert_eq!(
            out,
            FEATURE.replace(
                "- [x] Fixed a typo\n",
                "- [x] Fixed a typo\n- [ ] Second\n"
            )
        );
        assert_eq!(parse(&out).found.len(), 2);
        // An empty section: right under the heading.
        let body = "## Tasks\n- [ ] a\n## Found along the way\n## Notes\nx";
        let (out, _) = add_found(body, "b", false);
        assert_eq!(
            out,
            "## Tasks\n- [ ] a\n## Found along the way\n- [ ] b\n## Notes\nx"
        );
        // The last line of the body, without a newline.
        let (out, _) = add_found("## Found along the way\n- [ ] a", "b", false);
        assert_eq!(out, "## Found along the way\n- [ ] a\n- [ ] b\n");
    }

    fn vibe_plan_marker(body: &str) -> Option<(String, String)> {
        crate::body::parse_marker(body)
    }
}
