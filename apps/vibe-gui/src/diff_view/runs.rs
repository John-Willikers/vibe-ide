//! Highlight spans → paint runs for one diff line. Pure and unit tested.
//!
//! A [`vibe_proto::DiffRow`] carries syntax spans (`style`, byte offsets)
//! and word-diff emphasis spans that may overlap them. The view wants the
//! opposite: one display string and non-overlapping runs, each with a single
//! syntax style and an emphasis flag. Along the way tabs become spaces (to
//! the next [`TAB_WIDTH`] stop), control characters become `�`, a trailing
//! CR/LF is dropped and very long lines are cut at [`MAX_COLUMNS`].

use vibe_proto::Span;

pub const TAB_WIDTH: usize = 4;
/// Lines are cut here (with `…`): shaping megabyte-long lines would stall
/// the UI thread.
pub const MAX_COLUMNS: usize = 2_000;

/// One run of the display string: bytes `start..end`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    pub start: usize,
    pub end: usize,
    /// Syntax class id (0 = plain).
    pub style: u16,
    /// Word-diff emphasis (stronger background).
    pub emphasis: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Painted {
    pub text: String,
    /// Cover `text` exactly, in order; adjacent runs differ.
    pub runs: Vec<Run>,
}

/// Floor `i` (clamped to `s.len()`) to a char boundary.
fn floor_boundary(s: &str, i: usize) -> usize {
    let mut i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// `text` without one trailing `\n`, `\r\n` or `\r`.
fn strip_eol(text: &str) -> &str {
    let t = text.strip_suffix('\n').unwrap_or(text);
    t.strip_suffix('\r').unwrap_or(t)
}

/// Display text and runs for `text` with `spans`. Out-of-range, reversed
/// or mid-character spans are clamped, never a panic. Later syntax spans
/// win over earlier ones where they overlap.
pub fn paint(text: &str, spans: &[Span]) -> Painted {
    let text = strip_eol(text);
    // Nothing past MAX_COLUMNS chars is shown (each char is at least one
    // column), so the style buffers stop there; one more char tells
    // whether the "…" is needed.
    let n = text
        .char_indices()
        .nth(MAX_COLUMNS + 1)
        .map_or(text.len(), |(i, _)| i);
    let text = &text[..n];
    let mut style = vec![0u16; n];
    let mut emph = vec![false; n];
    for s in spans {
        let a = floor_boundary(text, s.start as usize);
        let b = floor_boundary(text, s.end as usize);
        if a >= b {
            continue;
        }
        if s.emphasis {
            emph[a..b].fill(true);
        } else {
            style[a..b].fill(s.style);
        }
    }
    let mut out = Painted::default();
    let mut col = 0usize;
    let push = |out: &mut Painted, piece: &str, st: u16, em: bool| {
        let start = out.text.len();
        out.text.push_str(piece);
        let end = out.text.len();
        match out.runs.last_mut() {
            Some(r) if r.style == st && r.emphasis == em && r.end == start => r.end = end,
            _ => out.runs.push(Run {
                start,
                end,
                style: st,
                emphasis: em,
            }),
        }
    };
    for (i, ch) in text.char_indices() {
        if col >= MAX_COLUMNS {
            push(&mut out, "…", 0, false);
            break;
        }
        let (st, em) = (style[i], emph[i]);
        match ch {
            '\t' => {
                let w = TAB_WIDTH - col % TAB_WIDTH;
                push(&mut out, &" ".repeat(w), st, em);
                col += w;
            }
            c if c.is_control() => {
                push(&mut out, "\u{FFFD}", st, em);
                col += 1;
            }
            c => {
                let mut buf = [0u8; 4];
                push(&mut out, c.encode_utf8(&mut buf), st, em);
                col += 1;
            }
        }
    }
    out
}

/// Width of `text` in display columns as [`paint`] lays it out (tabs to
/// stops, capped at [`MAX_COLUMNS`] + 1 for the ellipsis).
pub fn display_columns(text: &str) -> usize {
    let mut col = 0usize;
    for ch in strip_eol(text).chars() {
        if col >= MAX_COLUMNS {
            return MAX_COLUMNS + 1;
        }
        col += if ch == '\t' {
            TAB_WIDTH - col % TAB_WIDTH
        } else {
            1
        };
    }
    col
}

#[cfg(test)]
mod tests {
    use super::*;

    fn syn(start: u32, end: u32, style: u16) -> Span {
        Span {
            start,
            end,
            style,
            emphasis: false,
        }
    }
    fn emph(start: u32, end: u32) -> Span {
        Span {
            start,
            end,
            style: 0,
            emphasis: true,
        }
    }
    fn run(start: usize, end: usize, style: u16, emphasis: bool) -> Run {
        Run {
            start,
            end,
            style,
            emphasis,
        }
    }

    #[test]
    fn plain_text_is_one_run() {
        let p = paint("let x = 1;", &[]);
        assert_eq!(p.text, "let x = 1;");
        assert_eq!(p.runs, [run(0, 10, 0, false)]);
        assert_eq!(paint("", &[]).runs, []);
    }

    #[test]
    fn syntax_and_emphasis_merge_into_runs() {
        // "let greeting" : keyword 0..3, emphasis over "greeting" 4..12
        // that also partly overlaps a style-7 span 8..12.
        let p = paint("let greeting", &[syn(0, 3, 14), syn(8, 12, 7), emph(4, 12)]);
        assert_eq!(
            p.runs,
            [
                run(0, 3, 14, false),
                run(3, 4, 0, false),
                run(4, 8, 0, true),
                run(8, 12, 7, true),
            ]
        );
    }

    #[test]
    fn adjacent_equal_spans_merge() {
        let p = paint("abcd", &[syn(0, 2, 5), syn(2, 4, 5)]);
        assert_eq!(p.runs, [run(0, 4, 5, false)]);
    }

    #[test]
    fn out_of_range_and_reversed_spans_are_clamped() {
        let p = paint("abc", &[syn(1, 99, 3), syn(5, 2, 9), syn(50, 60, 4)]);
        assert_eq!(p.runs, [run(0, 1, 0, false), run(1, 3, 3, false)]);
    }

    #[test]
    fn mid_char_spans_snap_to_char_boundaries() {
        // "é" is bytes 0..2: a span starting inside it floors to 0.
        let p = paint("éxy", &[syn(1, 3, 2)]);
        assert_eq!(p.text, "éxy");
        assert_eq!(p.runs, [run(0, 3, 2, false), run(3, 4, 0, false)]);
        // Empty after flooring: ignored. Ending inside a char: floored too.
        let p = paint("é", &[syn(1, 1, 2), syn(0, 1, 3)]);
        assert_eq!(p.runs, [run(0, 2, 0, false)]);
        let p = paint("é", &[emph(1, 2)]);
        assert_eq!(p.runs, [run(0, 2, 0, true)]);
    }

    #[test]
    fn tabs_expand_to_stops_and_keep_their_style() {
        let p = paint("a\tb", &[syn(1, 2, 8)]);
        assert_eq!(p.text, "a   b");
        assert_eq!(
            p.runs,
            [
                run(0, 1, 0, false),
                run(1, 4, 8, false),
                run(4, 5, 0, false)
            ]
        );
        assert_eq!(paint("\t\tx", &[]).text, "        x");
        assert_eq!(display_columns("a\tb"), 5);
        assert_eq!(display_columns("\t\tx"), 9);
    }

    #[test]
    fn control_chars_and_line_endings() {
        assert_eq!(paint("a\u{1b}b\r\n", &[]).text, "a\u{FFFD}b");
        assert_eq!(paint("x\r", &[]).text, "x");
        assert_eq!(display_columns("ab\r\n"), 2);
    }

    #[test]
    fn long_lines_are_cut() {
        let long = "x".repeat(MAX_COLUMNS + 50);
        let p = paint(&long, &[]);
        assert_eq!(p.text.chars().count(), MAX_COLUMNS + 1);
        assert!(p.text.ends_with('…'));
        assert_eq!(p.runs.last().unwrap().end, p.text.len());
        assert_eq!(display_columns(&long), MAX_COLUMNS + 1);
        // Spans far past the cut (a megabyte line) are clamped, not a panic.
        let huge = "é".repeat(500_000);
        let p = paint(&huge, &[syn(0, 1_000_000, 3), emph(999_000, 1_000_000)]);
        assert_eq!(p.text.chars().count(), MAX_COLUMNS + 1);
        assert_eq!(p.runs.len(), 2, "styled cut text + plain ellipsis");
    }

    #[test]
    fn runs_cover_the_text_exactly() {
        let p = paint(
            "fn main() {\t// hi ünïcode",
            &[syn(0, 2, 14), emph(3, 7), syn(13, 30, 3)],
        );
        let mut at = 0;
        for r in &p.runs {
            assert_eq!(r.start, at);
            assert!(r.end > r.start);
            assert!(p.text.is_char_boundary(r.start) && p.text.is_char_boundary(r.end));
            at = r.end;
        }
        assert_eq!(at, p.text.len());
    }
}
