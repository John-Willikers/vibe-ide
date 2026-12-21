//! Unified and side-by-side row layouts of a [`TextDiff`].

use vibe_proto::{DiffRow, RowKind, SplitRow};

use crate::diff::{Block, HunkLine, Side, TextDiff};

fn line_row(side: &Side, kind: RowKind, i: u32, old: Option<u32>, new: Option<u32>) -> DiffRow {
    DiffRow {
        kind,
        old_line: old.map(|l| l + 1),
        new_line: new.map(|l| l + 1),
        text: side.line(i).to_owned(),
        highlights: side.spans(i),
    }
}

fn header_row(text: String) -> DiffRow {
    DiffRow {
        kind: RowKind::HunkHeader,
        old_line: None,
        new_line: None,
        text,
        highlights: Vec::new(),
    }
}

/// `old_start` / `new_start` are 0-based; the row carries them 1-based.
fn collapsed_row(old_start: u32, new_start: u32, count: u32) -> DiffRow {
    DiffRow {
        kind: RowKind::Collapsed { count },
        old_line: Some(old_start + 1),
        new_line: Some(new_start + 1),
        text: String::new(),
        highlights: Vec::new(),
    }
}

impl TextDiff {
    fn removed(&self, old: u32) -> DiffRow {
        line_row(&self.old, RowKind::Removed, old, Some(old), None)
    }
    fn added(&self, new: u32) -> DiffRow {
        line_row(&self.new, RowKind::Added, new, None, Some(new))
    }
    /// Context row as seen from one side (unified uses the new side).
    fn context(&self, from_old: bool, old: u32, new: u32) -> DiffRow {
        let (side, i) = if from_old {
            (&self.old, old)
        } else {
            (&self.new, new)
        };
        line_row(side, RowKind::Context, i, Some(old), Some(new))
    }

    /// Unified rows: per hunk a `HunkHeader`, then context / removed /
    /// added lines (removed before added). Collapsed gaps become one
    /// `Collapsed{count}` row each. Context rows carry new-side syntax spans.
    pub fn to_unified(&self) -> Vec<DiffRow> {
        let mut rows = Vec::new();
        for block in &self.blocks {
            match block {
                Block::Collapsed {
                    old_start,
                    new_start,
                    count,
                } => rows.push(collapsed_row(*old_start, *new_start, *count)),
                Block::Hunk(h) => {
                    rows.push(header_row(h.header()));
                    rows.extend(h.lines.iter().map(|l| match *l {
                        HunkLine::Context { old, new } => self.context(false, old, new),
                        HunkLine::Removed { old } => self.removed(old),
                        HunkLine::Added { new } => self.added(new),
                    }));
                }
            }
        }
        rows
    }

    /// Side-by-side rows. Hunk headers and collapsed gaps span both
    /// columns (`SplitRow::Full`). Within a change, the i-th removed line
    /// sits beside the i-th added line; the longer side gets blank cells.
    pub fn to_split(&self) -> Vec<SplitRow> {
        let mut rows = Vec::new();
        for block in &self.blocks {
            match block {
                Block::Collapsed {
                    old_start,
                    new_start,
                    count,
                } => rows.push(SplitRow::Full(collapsed_row(
                    *old_start, *new_start, *count,
                ))),
                Block::Hunk(h) => {
                    rows.push(SplitRow::Full(header_row(h.header())));
                    let mut i = 0;
                    while i < h.lines.len() {
                        if let HunkLine::Context { old, new } = h.lines[i] {
                            rows.push(self.context_pair(old, new));
                            i += 1;
                            continue;
                        }
                        let mut removed = Vec::new();
                        while let Some(&HunkLine::Removed { old }) = h.lines.get(i) {
                            removed.push(old);
                            i += 1;
                        }
                        let mut added = Vec::new();
                        while let Some(&HunkLine::Added { new }) = h.lines.get(i) {
                            added.push(new);
                            i += 1;
                        }
                        for k in 0..removed.len().max(added.len()) {
                            rows.push(SplitRow::Pair {
                                left: removed.get(k).map(|&o| self.removed(o)),
                                right: added.get(k).map(|&n| self.added(n)),
                            });
                        }
                    }
                }
            }
        }
        rows
    }

    fn context_pair(&self, old: u32, new: u32) -> SplitRow {
        SplitRow::Pair {
            left: Some(self.context(true, old, new)),
            right: Some(self.context(false, old, new)),
        }
    }

    /// Clamp an expand request (1-based starts, as on a `Collapsed` row)
    /// to lines that exist and are unchanged-aligned on both sides.
    fn expand_range(&self, old_start: u32, new_start: u32, count: u32) -> (u32, u32, u32) {
        let o = old_start.saturating_sub(1);
        let n = new_start.saturating_sub(1);
        let count = count
            .min(self.old.len().saturating_sub(o))
            .min(self.new.len().saturating_sub(n));
        (o, n, count)
    }

    /// Unified context rows for (part of) a collapsed region: `count`
    /// lines from 1-based `old_start` / `new_start`, with highlights.
    /// Out-of-range requests are clamped. Expanding part of a region (e.g.
    /// 20 lines at a time) works the same way.
    pub fn expand_unified(&self, old_start: u32, new_start: u32, count: u32) -> Vec<DiffRow> {
        let (o, n, count) = self.expand_range(old_start, new_start, count);
        (0..count)
            .map(|k| self.context(false, o + k, n + k))
            .collect()
    }

    /// Side-by-side version of [`TextDiff::expand_unified`].
    pub fn expand_split(&self, old_start: u32, new_start: u32, count: u32) -> Vec<SplitRow> {
        let (o, n, count) = self.expand_range(old_start, new_start, count);
        (0..count)
            .map(|k| self.context_pair(o + k, n + k))
            .collect()
    }
}

/// Free-function form of [`TextDiff::to_unified`].
pub fn to_unified(diff: &TextDiff) -> Vec<DiffRow> {
    diff.to_unified()
}

/// Free-function form of [`TextDiff::to_split`].
pub fn to_split(diff: &TextDiff) -> Vec<SplitRow> {
    diff.to_split()
}
