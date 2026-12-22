//! Issue body text: the hidden `vibe:plan` marker, the `Blocked by #N`
//! line, `#d3` draft references, and Markdown sections. Shared by publish
//! (writing bodies), the Issues view (reading them back) and the planner
//! tool server (the "Spike findings" section).

/// Start of the hidden marker every published body ends with.
pub const MARKER_START: &str = "<!-- vibe:plan";

/// `<!-- vibe:plan thread=<id> draft=<id> -->`.
pub fn marker(thread_id: &str, draft_id: &str) -> String {
    format!("{MARKER_START} thread={thread_id} draft={draft_id} -->")
}

/// The (thread, draft) ids of a body's marker, if it has one.
pub fn parse_marker(body: &str) -> Option<(String, String)> {
    let at = body.rfind(MARKER_START)?;
    let rest = &body[at + MARKER_START.len()..];
    let inner = &rest[..rest.find("-->")?];
    let (mut thread, mut draft) = (None, None);
    for word in inner.split_whitespace() {
        if let Some(v) = word.strip_prefix("thread=") {
            thread = Some(v.to_string());
        } else if let Some(v) = word.strip_prefix("draft=") {
            draft = Some(v.to_string());
        }
    }
    Some((thread?, draft.unwrap_or_default()))
}

/// The body without its marker (and the blank lines before it).
pub fn strip_marker(body: &str) -> String {
    match body.rfind(MARKER_START) {
        Some(at) => {
            let end = body[at..].find("-->").map_or(body.len(), |e| at + e + 3);
            format!("{}{}", body[..at].trim_end(), body[end..].trim_end())
        }
        None => body.trim_end().to_string(),
    }
}

/// `Blocked by #12, #14` for `[12, 14]`; `None` for none.
pub fn blocked_by_line(numbers: &[u64]) -> Option<String> {
    if numbers.is_empty() {
        return None;
    }
    let refs: Vec<String> = numbers.iter().map(|n| format!("#{n}")).collect();
    Some(format!("Blocked by {}", refs.join(", ")))
}

/// Whether a line is a `Blocked by ...` line (also `**Blocked by:**`,
/// `> Blocked by`, `- Blocked by`).
fn is_blocked_line(line: &str) -> bool {
    let l = line.trim_start_matches(|c: char| c.is_whitespace() || "*_>-".contains(c));
    l.get(..10)
        .is_some_and(|w| w.eq_ignore_ascii_case("blocked by"))
}

/// Whether a line is exactly the list publish writes
/// ([`blocked_by_line`]): `Blocked by #12, #14`, `#d3` draft references
/// too, trailing whitespace allowed. Prose that starts with "Blocked by"
/// is not.
fn is_written_blocked_line(line: &str) -> bool {
    let Some(rest) = line.trim_end().strip_prefix("Blocked by ") else {
        return false;
    };
    rest.split(',').all(|r| {
        r.trim().strip_prefix('#').is_some_and(|n| {
            let n = n.strip_prefix('d').unwrap_or(n);
            !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())
        })
    })
}

/// Which of `lines` are in a fenced code block (``` or ~~~, the fence
/// lines included). An unclosed fence runs to the end.
pub(crate) fn fenced(lines: &[&str]) -> Vec<bool> {
    let mut out = Vec::with_capacity(lines.len());
    let mut open: Option<(char, usize)> = None;
    for l in lines {
        let t = l.trim_start_matches(' ');
        let fence = (l.len() - t.len() <= 3).then(|| fence_of(t)).flatten();
        match (open, fence) {
            (None, Some(f)) => open = Some(f),
            (Some((c, n)), Some((c2, n2)))
                if c == c2 && n2 >= n && t.trim_end().chars().all(|x| x == c) =>
            {
                open = None;
                out.push(true);
                continue;
            }
            _ => {}
        }
        out.push(open.is_some());
    }
    out
}

/// A fence's character and length, if `t` starts with one.
fn fence_of(t: &str) -> Option<(char, usize)> {
    let c = t.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let n = t.chars().take_while(|x| *x == c).count();
    (n >= 3).then_some((c, n))
}

/// Issue numbers on the body's `Blocked by` lines (outside code blocks),
/// in order, no repeats.
pub fn parse_blocked_by(body: &str) -> Vec<u64> {
    let lines: Vec<&str> = body.lines().collect();
    let inside = fenced(&lines);
    let mut out = Vec::new();
    let found = lines
        .iter()
        .zip(&inside)
        .filter(|(l, f)| !**f && is_blocked_line(l));
    for (line, _) in found {
        for n in hash_numbers(line) {
            if !out.contains(&n) {
                out.push(n);
            }
        }
    }
    out
}

/// The body without the `Blocked by` lists publish wrote (it writes its
/// own); other lines, and anything in a code block, are kept.
pub fn strip_blocked_by(body: &str) -> String {
    let lines: Vec<&str> = body.lines().collect();
    let inside = fenced(&lines);
    lines
        .iter()
        .zip(&inside)
        .filter(|(l, f)| **f || !is_written_blocked_line(l))
        .map(|(l, _)| *l)
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

/// `#N` numbers in a line.
fn hash_numbers(line: &str) -> Vec<u64> {
    let b = line.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'#' {
            let start = i + 1;
            let mut end = start;
            while end < b.len() && b[end].is_ascii_digit() {
                end += 1;
            }
            if end > start
                && let Ok(n) = line[start..end].parse()
            {
                out.push(n);
            }
            i = end.max(start);
        } else {
            i += 1;
        }
    }
    out
}

/// Replace `#d3`-style draft references with `#<number>` where `number`
/// knows the draft; others are left as they are.
pub fn replace_draft_refs(body: &str, mut number: impl FnMut(&str) -> Option<u64>) -> String {
    let b = body.as_bytes();
    let mut out = String::with_capacity(body.len());
    let mut last = 0;
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'#'
            && i + 1 < b.len()
            && b[i + 1] == b'd'
            && (i == 0 || !b[i - 1].is_ascii_alphanumeric())
        {
            let start = i + 1;
            let mut end = start + 1;
            while end < b.len() && b[end].is_ascii_digit() {
                end += 1;
            }
            let word_end = end == b.len() || !(b[end].is_ascii_alphanumeric() || b[end] == b'_');
            if end > start + 1 && word_end {
                if let Some(n) = number(&body[start..end]) {
                    out.push_str(&body[last..i]);
                    out.push_str(&format!("#{n}"));
                    last = end;
                }
                i = end;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&body[last..]);
    out
}

/// Draft ids referenced as `#d3` in a body.
pub fn draft_refs(body: &str) -> Vec<String> {
    let mut found = Vec::new();
    replace_draft_refs(body, |id| {
        found.push(id.to_string());
        None
    });
    found
}

/// Replace the `## <heading>` section of a Markdown body (up to the next
/// `#`/`##` heading) with `content`; without one, add it before the
/// `## <before>` section if there is one, else at the end. Lines in
/// fenced code blocks are never headings.
pub fn set_section(body: &str, heading: &str, content: &str, before: Option<&str>) -> String {
    let title = format!("## {heading}");
    let lines: Vec<&str> = body.lines().collect();
    let inside = fenced(&lines);
    let is_top =
        |i: usize| !inside[i] && (lines[i].starts_with("# ") || lines[i].starts_with("## "));
    let heading_at = |t: &str| {
        (0..lines.len()).find(|&i| !inside[i] && lines[i].trim_end().eq_ignore_ascii_case(t))
    };
    let section = format!("{title}\n\n{}", content.trim());
    match heading_at(&title) {
        Some(start) => {
            let end = (start + 1..lines.len())
                .find(|&i| is_top(i))
                .unwrap_or(lines.len());
            let before = lines[..start].join("\n");
            let after = lines[end..].join("\n");
            let mut out = before.trim_end().to_string();
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            out.push_str(&section);
            if !after.trim().is_empty() {
                out.push_str("\n\n");
                out.push_str(after.trim());
            }
            out
        }
        None if body.trim().is_empty() => section,
        None => {
            let next = before.map(|b| format!("## {b}"));
            let at = next.and_then(|n| heading_at(&n));
            match at {
                Some(at) => {
                    let head = lines[..at].join("\n");
                    let tail = lines[at..].join("\n");
                    let head = head.trim_end();
                    if head.is_empty() {
                        format!("{section}\n\n{tail}")
                    } else {
                        format!("{head}\n\n{section}\n\n{tail}")
                    }
                }
                None => format!("{}\n\n{section}", body.trim_end()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markers_round_trip() {
        let body = format!("Hello\n\n{}", marker("t-1", "d2"));
        assert_eq!(parse_marker(&body), Some(("t-1".into(), "d2".into())));
        assert_eq!(strip_marker(&body), "Hello");
        assert_eq!(parse_marker("plain"), None);
        assert_eq!(strip_marker("plain\n"), "plain");
    }

    #[test]
    fn blocked_by_lines() {
        assert_eq!(
            blocked_by_line(&[12, 14]).as_deref(),
            Some("Blocked by #12, #14")
        );
        assert_eq!(blocked_by_line(&[]), None);
        let body = "Blocked by #12, #14\n\nText #99\n**Blocked by:** #3 and #12";
        assert_eq!(parse_blocked_by(body), vec![12, 14, 3]);
        // Only the list publish writes is stripped.
        assert_eq!(
            strip_blocked_by(body),
            "Text #99\n**Blocked by:** #3 and #12"
        );
        assert_eq!(strip_blocked_by("Blocked by #d2, #4  \nx"), "x");
    }

    #[test]
    fn blocked_by_prose_and_code_are_kept() {
        let body = "Blocked by #3\n\nBlocked by the upstream bug, see #7.\n\
                    Blocked by #1 and #2\n\n```\nBlocked by #5\n```\n~~~sh\nBlocked by #6\n~~~";
        assert_eq!(
            strip_blocked_by(body),
            "Blocked by the upstream bug, see #7.\nBlocked by #1 and #2\n\n\
             ```\nBlocked by #5\n```\n~~~sh\nBlocked by #6\n~~~"
        );
        // Code blocks aren't read either.
        assert_eq!(parse_blocked_by(body), vec![3, 7, 1, 2]);
    }

    #[test]
    fn draft_refs_are_replaced() {
        let s = "After #d2 and #d10, not #dx or a#d2 or #d2x; #d3.";
        let out = replace_draft_refs(s, |id| match id {
            "d2" => Some(12),
            "d10" => Some(20),
            _ => None,
        });
        assert_eq!(out, "After #12 and #20, not #dx or a#d2 or #d2x; #d3.");
        assert_eq!(draft_refs(s), vec!["d2", "d10", "d3"]);
        assert_eq!(replace_draft_refs("#d", |_| Some(1)), "#d");
    }

    #[test]
    fn sections_are_replaced_or_appended() {
        let body = "## Why\n\nBecause.\n\n## Spike findings\n\nold\n\n## Open questions\n\n- x";
        let out = set_section(body, "Spike findings", "new\n", None);
        assert_eq!(
            out,
            "## Why\n\nBecause.\n\n## Spike findings\n\nnew\n\n## Open questions\n\n- x"
        );
        assert_eq!(
            set_section("## Why\n\nx", "Spike findings", "f", Some("Open questions")),
            "## Why\n\nx\n\n## Spike findings\n\nf"
        );
        assert_eq!(
            set_section(
                "## Why\n\nx\n\n## Open questions\n\n- q",
                "Spike findings",
                "f",
                Some("Open questions")
            ),
            "## Why\n\nx\n\n## Spike findings\n\nf\n\n## Open questions\n\n- q"
        );
        assert_eq!(
            set_section("", "Spike findings", "f", None),
            "## Spike findings\n\nf"
        );
    }

    #[test]
    fn headings_in_code_blocks_are_not_sections() {
        let body = "## Spike findings\n\nRun:\n\n```sh\n# comment\n## not a heading\nmake\n```\n\n\
                    ~~~\n# also code\n~~~\n\n## Open questions\n\n- q";
        assert_eq!(
            set_section(body, "Spike findings", "new", None),
            "## Spike findings\n\nnew\n\n## Open questions\n\n- q"
        );
        // A heading-like line in code is not the section itself either.
        let code = "```\n## Spike findings\n```";
        assert_eq!(
            set_section(code, "Spike findings", "f", None),
            "```\n## Spike findings\n```\n\n## Spike findings\n\nf"
        );
        // A longer fence isn't closed by a shorter one.
        let long = "## Spike findings\n\n````\n```\n# x\n````\n\n## Next\n\ny";
        assert_eq!(
            set_section(long, "Spike findings", "f", None),
            "## Spike findings\n\nf\n\n## Next\n\ny"
        );
    }
}
