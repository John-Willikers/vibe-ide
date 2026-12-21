//! Plain-text renders of rows, for golden tests and debugging.
//!
//! Emphasis spans are shown as `[`…`]` around the emphasized bytes;
//! syntax spans are not shown.

use vibe_proto::{DiffRow, RowKind, SplitRow};

/// Width (in chars) of the left column in [`render_split_for_test`].
const SPLIT_COL: usize = 36;

fn num(n: Option<u32>) -> String {
    n.map_or_else(|| "    ".to_owned(), |n| format!("{n:>4}"))
}

/// Row text with emphasis spans bracketed. Panics if a span is not on a
/// char boundary, which is exactly what the tests want to catch.
fn marked(row: &DiffRow) -> String {
    let mut emph: Vec<_> = row.highlights.iter().filter(|s| s.emphasis).collect();
    emph.sort_by_key(|s| s.start);
    let mut out = String::new();
    let mut pos = 0usize;
    for s in emph {
        let (a, b) = (s.start as usize, s.end as usize);
        out.push_str(&row.text[pos..a]);
        out.push('[');
        out.push_str(&row.text[a..b]);
        out.push(']');
        pos = b;
    }
    out.push_str(&row.text[pos..]);
    out
}

fn marker_line(row: &DiffRow) -> Option<String> {
    match row.kind {
        RowKind::HunkHeader => Some(row.text.clone()),
        RowKind::Collapsed { count } => Some(format!(
            "⋯ {count} unchanged line{} (old {}, new {})",
            if count == 1 { "" } else { "s" },
            num(row.old_line).trim(),
            num(row.new_line).trim()
        )),
        _ => None,
    }
}

/// `"  12   12 │ context"`, `"- 13      │ removed"`, `"+      13 │ added"`.
pub fn render_unified_for_test(rows: &[DiffRow]) -> String {
    let mut out = String::new();
    for row in rows {
        if let Some(m) = marker_line(row) {
            out.push_str(&m);
        } else {
            let sign = match row.kind {
                RowKind::Removed => '-',
                RowKind::Added => '+',
                _ => ' ',
            };
            out.push_str(&format!(
                "{sign}{} {} │ {}",
                num(row.old_line),
                num(row.new_line),
                marked(row)
            ));
        }
        out.push('\n');
    }
    out
}

fn cell(row: Option<&DiffRow>, is_left: bool) -> String {
    let Some(row) = row else {
        return "     ".to_owned();
    };
    let sign = match row.kind {
        RowKind::Removed => '-',
        RowKind::Added => '+',
        _ => ' ',
    };
    let n = if is_left { row.old_line } else { row.new_line };
    format!("{}{sign}{}", num(n), marked(row))
}

/// Two columns: `old │ new`, blank cells for one-sided rows.
pub fn render_split_for_test(rows: &[SplitRow]) -> String {
    let mut out = String::new();
    for row in rows {
        match row {
            SplitRow::Full(r) => out.push_str(&marker_line(r).unwrap_or_else(|| marked(r))),
            SplitRow::Pair { left, right } => {
                let l = cell(left.as_ref(), true);
                let pad = SPLIT_COL.saturating_sub(l.chars().count());
                let r = cell(right.as_ref(), false);
                out.push_str(format!("{l}{} │ {r}", " ".repeat(pad)).trim_end());
            }
        }
        out.push('\n');
    }
    out
}
