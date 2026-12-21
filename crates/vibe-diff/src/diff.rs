//! Line diff (imara-diff Histogram) grouped into hunks and collapsed gaps.

use std::collections::HashMap;
use std::ops::Range;

use imara_diff::{Algorithm, Diff, InternedInput};
use vibe_proto::Span;

use crate::highlight::{Language, LineSpans, highlight};
use crate::text::{LineRange, missing_newline, split_lines};
use crate::word::{WordBudget, pair_and_emphasize};

/// Either side larger than this (bytes) is not diffed at all.
pub const TOO_LARGE_BYTES: usize = 20 * 1024 * 1024;
/// Either side larger than this (bytes) is diffed without highlighting or word diff.
pub const HUGE_BYTES: usize = 2 * 1024 * 1024;
/// Either side with more lines than this is diffed without highlighting or word diff.
pub const HUGE_LINES: usize = 50_000;

/// How to build a [`TextDiff`].
#[derive(Debug, Clone, PartialEq)]
pub struct DiffOptions {
    /// Unchanged lines shown around each change (default 3).
    pub context: u32,
    /// Show the whole file: no collapsed regions.
    pub full: bool,
    /// Syntax-highlight with this language (`None` = no syntax spans).
    /// [`crate::file_diff`] fills it from the path when `None`.
    pub language: Option<Language>,
    /// Compute syntax spans at all.
    pub highlight: bool,
    /// Compute word-level emphasis.
    pub word_diff: bool,
}

impl Default for DiffOptions {
    fn default() -> Self {
        Self {
            context: 3,
            full: false,
            language: None,
            highlight: true,
            word_diff: true,
        }
    }
}

impl DiffOptions {
    /// Defaults with the language guessed from `path`.
    pub fn for_path(path: &str) -> Self {
        Self {
            language: Language::from_path(path),
            ..Self::default()
        }
    }
}

/// A run of the diff: a hunk of shown lines, or a collapsed unchanged gap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    Hunk(Hunk),
    /// `count` unchanged lines starting at 0-based `old_start` / `new_start`.
    Collapsed {
        old_start: u32,
        new_start: u32,
        count: u32,
    },
}

/// A hunk: context, removed and added lines (0-based line indices).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hunk {
    pub old_start: u32,
    pub old_len: u32,
    pub new_start: u32,
    pub new_len: u32,
    pub lines: Vec<HunkLine>,
}

impl Hunk {
    /// Git-style header, e.g. `@@ -12,7 +12,8 @@`.
    pub fn header(&self) -> String {
        fn part(start: u32, len: u32) -> String {
            match len {
                0 => format!("{start},0"),
                1 => format!("{}", start + 1),
                _ => format!("{},{}", start + 1, len),
            }
        }
        format!(
            "@@ -{} +{} @@",
            part(self.old_start, self.old_len),
            part(self.new_start, self.new_len)
        )
    }
}

/// One line of a hunk, by 0-based line index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HunkLine {
    Context { old: u32, new: u32 },
    Removed { old: u32 },
    Added { new: u32 },
}

/// One side of a diff: text, line table, syntax and emphasis spans.
#[derive(Debug, Clone, Default)]
pub(crate) struct Side<'a> {
    /// Borrowed from the caller: no copy of the file.
    pub text: &'a str,
    pub lines: Vec<LineRange>,
    /// Per-line syntax spans; empty when not highlighted.
    pub syntax: Vec<LineSpans>,
    /// Word-diff emphasis by 0-based line index.
    pub emph: HashMap<u32, Vec<Range<u32>>>,
}

impl<'a> Side<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            lines: split_lines(text),
            text,
            ..Self::default()
        }
    }

    /// Content of line `i` (no terminator).
    pub fn line(&self, i: u32) -> &'a str {
        let l = &self.lines[i as usize];
        &self.text[l.start..l.end]
    }

    /// Content plus terminator: what the line diff compares.
    fn line_full(&self, i: usize) -> &'a str {
        let l = &self.lines[i];
        &self.text[l.start..l.end_full]
    }

    /// Syntax spans then emphasis spans for line `i`.
    pub fn spans(&self, i: u32) -> Vec<Span> {
        let mut out: Vec<Span> = self.syntax.get(i as usize).cloned().unwrap_or_default();
        if let Some(emph) = self.emph.get(&i) {
            out.extend(emph.iter().map(|r| Span {
                start: r.start,
                end: r.end,
                style: 0,
                emphasis: true,
            }));
        }
        out
    }

    pub fn len(&self) -> u32 {
        self.lines.len() as u32
    }
}

/// The diff of two texts: hunks, collapsed gaps, and per-line spans.
/// Turn it into rows with [`TextDiff::to_unified`] / [`TextDiff::to_split`].
/// Borrows both texts; nothing is copied.
#[derive(Debug, Clone)]
pub struct TextDiff<'a> {
    pub(crate) old: Side<'a>,
    pub(crate) new: Side<'a>,
    pub(crate) blocks: Vec<Block>,
    old_no_newline_at_eof: bool,
    new_no_newline_at_eof: bool,
    too_large: bool,
    degraded: bool,
    additions: u32,
    deletions: u32,
}

impl TextDiff<'_> {
    pub fn blocks(&self) -> &[Block] {
        &self.blocks
    }
    /// The old text does not end with a newline.
    pub fn old_no_newline_at_eof(&self) -> bool {
        self.old_no_newline_at_eof
    }
    /// The new text does not end with a newline.
    pub fn new_no_newline_at_eof(&self) -> bool {
        self.new_no_newline_at_eof
    }
    /// A side exceeded [`TOO_LARGE_BYTES`]: no blocks were computed.
    pub fn too_large(&self) -> bool {
        self.too_large
    }
    /// A side exceeded [`HUGE_BYTES`] / [`HUGE_LINES`]: rows exist but
    /// without syntax or word-diff spans.
    pub fn degraded(&self) -> bool {
        self.degraded
    }
    /// Number of added lines.
    pub fn additions(&self) -> u32 {
        self.additions
    }
    /// Number of removed lines.
    pub fn deletions(&self) -> u32 {
        self.deletions
    }
    /// True when the texts are identical.
    pub fn is_unchanged(&self) -> bool {
        !self.too_large && self.additions == 0 && self.deletions == 0
    }
}

/// Diff two texts line by line (Histogram), lines compared exactly
/// including their terminators — so a CRLF→LF or a dropped final newline
/// is a change, as in git, even though the row text looks identical.
pub fn diff_text<'a>(old: &'a str, new: &'a str, opts: &DiffOptions) -> TextDiff<'a> {
    let mut td = TextDiff {
        old: Side::default(),
        new: Side::default(),
        blocks: Vec::new(),
        old_no_newline_at_eof: missing_newline(old),
        new_no_newline_at_eof: missing_newline(new),
        too_large: false,
        degraded: false,
        additions: 0,
        deletions: 0,
    };
    if old.len() > TOO_LARGE_BYTES || new.len() > TOO_LARGE_BYTES {
        td.too_large = true;
        return td;
    }
    td.old = Side::new(old);
    td.new = Side::new(new);
    td.degraded = [&td.old, &td.new]
        .iter()
        .any(|s| s.text.len() > HUGE_BYTES || s.lines.len() > HUGE_LINES);

    let changes = line_changes(&td.old, &td.new);
    td.deletions = changes.iter().map(|c| c.before.len() as u32).sum();
    td.additions = changes.iter().map(|c| c.after.len() as u32).sum();

    if opts.word_diff && !td.degraded {
        let mut budget = WordBudget::new();
        for c in &changes {
            add_emphasis(&mut td.old, &mut td.new, c, &mut budget);
        }
    }
    if opts.highlight
        && !td.degraded
        && let Some(lang) = opts.language
    {
        let (old_syntax, new_syntax) = highlight_pair(lang, td.old.text, td.new.text);
        td.old.syntax = old_syntax;
        td.new.syntax = new_syntax;
    }
    td.blocks = build_blocks(&changes, td.old.len(), td.new.len(), opts);
    td
}

/// Highlight both sides; big inputs run on two threads (each side is an
/// independent tree-sitter parse, which dominates the cost). [`highlight`]
/// itself catches panics and enforces its time budget per side.
fn highlight_pair(lang: Language, old: &str, new: &str) -> (Vec<LineSpans>, Vec<LineSpans>) {
    const PARALLEL_MIN_BYTES: usize = 64 * 1024;
    if old.is_empty() || new.is_empty() || old.len() + new.len() < PARALLEL_MIN_BYTES {
        return (highlight(lang, old), highlight(lang, new));
    }
    std::thread::scope(|scope| {
        let old_job = scope.spawn(|| highlight(lang, old));
        let new_syntax = highlight(lang, new);
        let old_syntax = old_job
            .join()
            .unwrap_or_else(|_| vec![Vec::new(); split_lines(old).len()]);
        (old_syntax, new_syntax)
    })
}

/// Whole new file as additions (for an added file).
pub fn all_added<'a>(new: &'a str, opts: &DiffOptions) -> TextDiff<'a> {
    diff_text("", new, opts)
}

/// Whole old file as removals (for a deleted file).
pub fn all_removed<'a>(old: &'a str, opts: &DiffOptions) -> TextDiff<'a> {
    diff_text(old, "", opts)
}

#[derive(Debug, Clone)]
pub(crate) struct Change {
    pub before: Range<u32>,
    pub after: Range<u32>,
}

fn line_changes(old: &Side, new: &Side) -> Vec<Change> {
    let mut input: InternedInput<&str> = InternedInput::default();
    input.reserve(old.len(), new.len());
    input.update_before((0..old.lines.len()).map(|i| old.line_full(i)));
    input.update_after((0..new.lines.len()).map(|i| new.line_full(i)));
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_lines(&input);
    diff.hunks()
        .map(|h| Change {
            before: h.before,
            after: h.after,
        })
        .collect()
}

fn add_emphasis(old: &mut Side, new: &mut Side, c: &Change, budget: &mut WordBudget) {
    let removed: Vec<&str> = c.before.clone().map(|i| old.line(i)).collect();
    let added: Vec<&str> = c.after.clone().map(|i| new.line(i)).collect();
    let found: Vec<_> = pair_and_emphasize(&removed, &added, budget)
        .into_iter()
        .map(|p| {
            (
                c.before.start + p.removed as u32,
                p.old,
                c.after.start + p.added as u32,
                p.new,
            )
        })
        .collect();
    let to_u32 = |v: Vec<Range<usize>>| -> Vec<Range<u32>> {
        v.into_iter()
            .map(|r| r.start as u32..r.end as u32)
            .collect()
    };
    for (oi, oe, ni, ne) in found {
        if !oe.is_empty() {
            old.emph.insert(oi, to_u32(oe));
        }
        if !ne.is_empty() {
            new.emph.insert(ni, to_u32(ne));
        }
    }
}

/// Group changes into hunks with `context` lines around them; everything
/// unchanged and outside a hunk becomes a `Collapsed` block.
fn build_blocks(changes: &[Change], old_len: u32, new_len: u32, opts: &DiffOptions) -> Vec<Block> {
    let ctx = if opts.full {
        u32::MAX / 4
    } else {
        opts.context
    };
    let mut blocks = Vec::new();

    if changes.is_empty() {
        if old_len > 0 {
            if opts.full {
                blocks.push(Block::Hunk(Hunk {
                    old_start: 0,
                    old_len,
                    new_start: 0,
                    new_len,
                    lines: (0..old_len)
                        .map(|i| HunkLine::Context { old: i, new: i })
                        .collect(),
                }));
            } else {
                blocks.push(Block::Collapsed {
                    old_start: 0,
                    new_start: 0,
                    count: old_len,
                });
            }
        }
        return blocks;
    }

    // Group changes whose separating unchanged run is at most 2*ctx.
    let mut groups: Vec<&[Change]> = Vec::new();
    let mut start = 0;
    for i in 1..=changes.len() {
        let split = i == changes.len()
            || changes[i].before.start - changes[i - 1].before.end > ctx.saturating_mul(2);
        if split {
            groups.push(&changes[start..i]);
            start = i;
        }
    }

    // Cursor: first line not yet emitted, on each side.
    let (mut co, mut cn) = (0u32, 0u32);
    for group in groups {
        let first = &group[0];
        let last = &group[group.len() - 1];
        let lead = ctx.min(first.before.start - co);
        let (ho, hn) = (first.before.start - lead, first.after.start - lead);
        if ho > co {
            blocks.push(Block::Collapsed {
                old_start: co,
                new_start: cn,
                count: ho - co,
            });
        }
        let trail = ctx.min(old_len - last.before.end);
        let (eo, en) = (last.before.end + trail, last.after.end + trail);

        let mut lines = Vec::new();
        let (mut o, mut n) = (ho, hn);
        for c in group {
            while o < c.before.start {
                lines.push(HunkLine::Context { old: o, new: n });
                o += 1;
                n += 1;
            }
            lines.extend(c.before.clone().map(|old| HunkLine::Removed { old }));
            lines.extend(c.after.clone().map(|new| HunkLine::Added { new }));
            o = c.before.end;
            n = c.after.end;
        }
        while o < eo {
            lines.push(HunkLine::Context { old: o, new: n });
            o += 1;
            n += 1;
        }
        blocks.push(Block::Hunk(Hunk {
            old_start: ho,
            old_len: eo - ho,
            new_start: hn,
            new_len: en - hn,
            lines,
        }));
        co = eo;
        cn = en;
    }
    if co < old_len {
        blocks.push(Block::Collapsed {
            old_start: co,
            new_start: cn,
            count: old_len - co,
        });
    }
    debug_assert_eq!(new_len - cn, old_len - co);
    blocks
}
