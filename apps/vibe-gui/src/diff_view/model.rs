//! The diff paint-row model: what the virtualized list shows, built from
//! the daemon's [`FileDiff`]s. Pure and unit tested.
//!
//! The list never copies rows: a [`PaintRow`] points into
//! `files[file].rows` (unified) or `files[file].split` (side by side), plus
//! a few synthetic rows (file headers in "All changes", "No newline at end
//! of file" markers, binary / too-large notices).

use vibe_proto::{ChangedFile, DiffMode, DiffRow, FileDiff, FileStatus, RowKind, SplitRow};

use super::runs;

/// A placeholder shown instead of rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notice {
    /// "Binary file changed".
    Binary,
    /// "File too large to diff".
    TooLarge,
    /// No line changes (a rename, a mode change, an empty file).
    NoChanges,
}

/// One row of the virtualized diff list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaintRow {
    /// Blank spacer between files ("All changes" only).
    Gap,
    /// Per-file header ("All changes" only).
    FileHeader {
        file: usize,
    },
    /// `files[file].rows[ix]` (unified) or `files[file].split[ix]` (split).
    Row {
        file: usize,
        ix: usize,
    },
    /// "\ No newline at end of file" after the last line of the old
    /// and/or new side.
    NoNewline {
        file: usize,
        old: bool,
        new: bool,
    },
    Notice {
        file: usize,
        notice: Notice,
    },
}

/// Flatten `files` into paint rows. `headers`: emit a [`PaintRow::FileHeader`]
/// before each file (the stacked "All changes" view); a file for which
/// `folded(file)` is true then shows only its header.
pub fn flatten(
    files: &[FileDiff],
    mode: DiffMode,
    headers: bool,
    folded: impl Fn(usize) -> bool,
) -> Vec<PaintRow> {
    flatten_visible(files, mode, headers, folded, |_| false)
}

/// [`flatten`] leaving out the files for which `hidden` is true (e.g. the
/// "All changes" view filtered to one agent's files).
pub fn flatten_visible(
    files: &[FileDiff],
    mode: DiffMode,
    headers: bool,
    folded: impl Fn(usize) -> bool,
    hidden: impl Fn(usize) -> bool,
) -> Vec<PaintRow> {
    let mut out = Vec::new();
    let mut shown = 0;
    for (file, f) in files.iter().enumerate() {
        if hidden(file) {
            continue;
        }
        shown += 1;
        if headers {
            if shown > 1 {
                out.push(PaintRow::Gap);
            }
            out.push(PaintRow::FileHeader { file });
            if folded(file) {
                continue;
            }
        }
        if f.binary {
            out.push(PaintRow::Notice {
                file,
                notice: Notice::Binary,
            });
            continue;
        }
        if f.too_large {
            out.push(PaintRow::Notice {
                file,
                notice: Notice::TooLarge,
            });
            continue;
        }
        let (len, (old_a, new_a)) = match mode {
            DiffMode::Unified => (f.rows.len(), unified_anchors(f)),
            DiffMode::SideBySide => (f.split.len(), split_anchors(f)),
        };
        if len == 0 {
            out.push(PaintRow::Notice {
                file,
                notice: Notice::NoChanges,
            });
            continue;
        }
        for ix in 0..len {
            out.push(PaintRow::Row { file, ix });
            let old = old_a == Some(ix);
            let new = new_a == Some(ix);
            if old || new {
                out.push(PaintRow::NoNewline { file, old, new });
            }
        }
    }
    out
}

/// Rows after which the old / new "no newline" markers go: the row with
/// that side's last line. `None` when the flag is off or the end of the
/// file is folded away (the rows end in a collapsed block).
fn unified_anchors(f: &FileDiff) -> (Option<usize>, Option<usize>) {
    let rows = &f.rows;
    if rows
        .last()
        .is_none_or(|r| matches!(r.kind, RowKind::Collapsed { .. }))
    {
        return (None, None);
    }
    let old = f
        .old_no_newline_at_eof
        .then(|| {
            rows.iter().rposition(|r| {
                r.old_line.is_some() && matches!(r.kind, RowKind::Context | RowKind::Removed)
            })
        })
        .flatten();
    let new = f
        .new_no_newline_at_eof
        .then(|| {
            rows.iter().rposition(|r| {
                r.new_line.is_some() && matches!(r.kind, RowKind::Context | RowKind::Added)
            })
        })
        .flatten();
    (old, new)
}

fn split_anchors(f: &FileDiff) -> (Option<usize>, Option<usize>) {
    let rows = &f.split;
    match rows.last() {
        None => return (None, None),
        Some(SplitRow::Full(r)) if matches!(r.kind, RowKind::Collapsed { .. }) => {
            return (None, None);
        }
        _ => {}
    }
    let side = |left: bool| {
        rows.iter().rposition(|r| match r {
            SplitRow::Pair { left: l, right: r } => {
                let cell = if left { l } else { r };
                cell.as_ref().is_some_and(|c| {
                    if left {
                        c.old_line.is_some()
                    } else {
                        c.new_line.is_some()
                    }
                })
            }
            SplitRow::Full(_) => false,
        })
    };
    let old = f.old_no_newline_at_eof.then(|| side(true)).flatten();
    let new = f.new_no_newline_at_eof.then(|| side(false)).flatten();
    (old, new)
}

// ---- collapsed rows and expanding them ---------------------------------

/// A row type that can be a collapsed block (`DiffRow` for unified,
/// `SplitRow` for side by side).
pub trait LayoutRow: Sized {
    /// `(old_start, new_start, count)` of a collapsed row (1-based starts).
    fn collapsed(&self) -> Option<(u32, u32, u32)>;
    fn make_collapsed(old_start: u32, new_start: u32, count: u32) -> Self;
}

fn collapsed_row(old_start: u32, new_start: u32, count: u32) -> DiffRow {
    DiffRow {
        kind: RowKind::Collapsed { count },
        old_line: Some(old_start),
        new_line: Some(new_start),
        text: String::new(),
        highlights: Vec::new(),
    }
}

impl LayoutRow for DiffRow {
    fn collapsed(&self) -> Option<(u32, u32, u32)> {
        match self.kind {
            RowKind::Collapsed { count } => Some((self.old_line?, self.new_line?, count)),
            _ => None,
        }
    }
    fn make_collapsed(old_start: u32, new_start: u32, count: u32) -> Self {
        collapsed_row(old_start, new_start, count)
    }
}

impl LayoutRow for SplitRow {
    fn collapsed(&self) -> Option<(u32, u32, u32)> {
        match self {
            SplitRow::Full(r) => r.collapsed(),
            SplitRow::Pair { .. } => None,
        }
    }
    fn make_collapsed(old_start: u32, new_start: u32, count: u32) -> Self {
        SplitRow::Full(collapsed_row(old_start, new_start, count))
    }
}

/// Which part of a collapsed block to reveal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expand {
    All,
    /// The first `n` hidden lines (continuing the hunk above downwards).
    Top(u32),
    /// The last `n` hidden lines (just above the next hunk).
    Bottom(u32),
}

/// How many lines the partial expand buttons reveal.
pub const EXPAND_STEP: u32 = 20;

/// The `ExpandDiff` range `(old_start, new_start, count)` for revealing
/// `which` part of the collapsed block `(old, new, count)`.
pub fn expand_range(old: u32, new: u32, count: u32, which: Expand) -> (u32, u32, u32) {
    match which {
        Expand::All => (old, new, count),
        Expand::Top(n) => (old, new, n.min(count)),
        Expand::Bottom(n) => {
            let n = n.min(count);
            let skip = count - n;
            (old + skip, new + skip, n)
        }
    }
}

/// Splice the rows an `ExpandDiff` returned (`got`, starting at 1-based
/// `old_start` / `new_start`) into `rows` in place of the part of the
/// collapsed block they cover. Whatever stays hidden above or below
/// becomes a smaller collapsed row. Returns false (and changes nothing)
/// when no collapsed block of `rows` covers the range (the diff moved on)
/// or `got` is empty.
pub fn splice_expanded<R: LayoutRow>(
    rows: &mut Vec<R>,
    old_start: u32,
    new_start: u32,
    got: Vec<R>,
) -> bool {
    if got.is_empty() {
        return false;
    }
    let Some((ix, (o, n, c))) = rows.iter().enumerate().find_map(|(ix, r)| {
        let (o, n, c) = r.collapsed()?;
        let inside = (o..o.saturating_add(c)).contains(&old_start);
        let aligned = old_start.checked_sub(o) == new_start.checked_sub(n);
        (inside && aligned).then_some((ix, (o, n, c)))
    }) else {
        return false;
    };
    let k = (got.len() as u32).min(o + c - old_start);
    let mut replacement = Vec::with_capacity(got.len() + 2);
    let above = old_start - o;
    if above > 0 {
        replacement.push(R::make_collapsed(o, n, above));
    }
    replacement.extend(got.into_iter().take(k as usize));
    let below = o + c - old_start - k;
    if below > 0 {
        replacement.push(R::make_collapsed(old_start + k, new_start + k, below));
    }
    rows.splice(ix..=ix, replacement);
    true
}

// ---- stats, gutters, widths ---------------------------------------------

/// `(additions, deletions)` shown in the rows of `f`.
pub fn file_stats(f: &FileDiff) -> (u32, u32) {
    let mut adds = 0;
    let mut dels = 0;
    for r in &f.rows {
        match r.kind {
            RowKind::Added => adds += 1,
            RowKind::Removed => dels += 1,
            _ => {}
        }
    }
    for r in &f.split {
        if let SplitRow::Pair { left, right } = r {
            if left.as_ref().is_some_and(|l| l.kind == RowKind::Removed) {
                dels += 1;
            }
            if right.as_ref().is_some_and(|r| r.kind == RowKind::Added) {
                adds += 1;
            }
        }
    }
    (adds, dels)
}

fn row_max_line(r: &DiffRow) -> u32 {
    let base = r.old_line.unwrap_or(0).max(r.new_line.unwrap_or(0));
    match r.kind {
        RowKind::Collapsed { count } => base.saturating_add(count.saturating_sub(1)),
        _ => base,
    }
}

/// Largest line number any row of `files` shows (sizes the gutters).
pub fn max_line_number(files: &[FileDiff]) -> u32 {
    let mut max = 0;
    for f in files {
        for r in &f.rows {
            max = max.max(row_max_line(r));
        }
        for r in &f.split {
            match r {
                SplitRow::Full(r) => max = max.max(row_max_line(r)),
                SplitRow::Pair { left, right } => {
                    for c in [left, right].into_iter().flatten() {
                        max = max.max(row_max_line(c));
                    }
                }
            }
        }
    }
    max
}

/// Characters a line-number gutter needs for `max_line`: its digit count,
/// at least [`MIN_GUTTER_DIGITS`].
pub fn gutter_digits(max_line: u32) -> usize {
    let digits = max_line.checked_ilog10().map_or(1, |d| d as usize + 1);
    digits.max(MIN_GUTTER_DIGITS)
}

/// Gutters never shrink below this many digits (keeps short diffs tidy).
pub const MIN_GUTTER_DIGITS: usize = 3;

/// Widest line of `files` in display columns (tabs expanded), for the
/// horizontal scroll range.
pub fn max_columns(files: &[FileDiff]) -> usize {
    let mut max = 0;
    let mut see = |r: &DiffRow| {
        if !matches!(r.kind, RowKind::HunkHeader | RowKind::Collapsed { .. }) {
            max = max.max(runs::display_columns(&r.text));
        }
    };
    for f in files {
        f.rows.iter().for_each(&mut see);
        for r in &f.split {
            if let SplitRow::Pair { left, right } = r {
                left.iter().chain(right.iter()).for_each(&mut see);
            }
        }
    }
    max
}

// ---- live updates ---------------------------------------------------------

/// What a diff view watches in `SessionInfo.files` for one file: status,
/// churn and the content stamp (which moves on any edit, even one keeping
/// the counts, and for binaries).
pub type FileSig = (FileStatus, u32, u32, u64);

/// [`FileSig`] per path, sorted by path: of the shown file (`Some(path)`)
/// or of every file (`None`).
pub type Signature = Vec<(String, FileSig)>;

pub fn signature(files: &[ChangedFile], path: Option<&str>) -> Signature {
    let mut sig: Signature = files
        .iter()
        .filter(|f| path.is_none_or(|p| p == f.path))
        .map(|f| {
            (
                f.path.clone(),
                (f.status.clone(), f.additions, f.deletions, f.stamp),
            )
        })
        .collect();
    sig.sort_by(|a, b| a.0.cmp(&b.0));
    sig
}

/// Paths whose entry differs between two signatures: `(refetch, removed)`
/// where `refetch` are new or changed paths and `removed` are gone.
pub fn changed_paths(old: &Signature, new: &Signature) -> (Vec<String>, Vec<String>) {
    let old_map: std::collections::HashMap<&str, &FileSig> =
        old.iter().map(|(p, s)| (p.as_str(), s)).collect();
    let new_map: std::collections::HashMap<&str, &FileSig> =
        new.iter().map(|(p, s)| (p.as_str(), s)).collect();
    let refetch = new
        .iter()
        .filter(|(p, s)| old_map.get(p.as_str()) != Some(&s))
        .map(|(p, _)| p.clone())
        .collect();
    let removed = old
        .iter()
        .filter(|(p, _)| !new_map.contains_key(p.as_str()))
        .map(|(p, _)| p.clone())
        .collect();
    (refetch, removed)
}

/// "All changes" refetches at most this many changed files one request
/// (`GetDiffFiles`); more and it reloads everything.
pub const MAX_PATH_REFETCH: usize = 20;

/// How "All changes" catches up with changed files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refresh {
    Nothing,
    /// Just these files (`GetDiffFiles`).
    Paths(Vec<String>),
    /// Too many: one `GetDiff { path: None }`.
    Everything,
}

pub fn plan_refresh(refetch: Vec<String>) -> Refresh {
    match refetch.len() {
        0 => Refresh::Nothing,
        n if n > MAX_PATH_REFETCH => Refresh::Everything,
        _ => Refresh::Paths(refetch),
    }
}

/// "All changes" order: path, case-insensitively, then exactly.
pub fn sort_files(files: &mut [FileDiff]) {
    files.sort_by(|a, b| {
        a.path
            .to_lowercase()
            .cmp(&b.path.to_lowercase())
            .then_with(|| a.path.cmp(&b.path))
    });
}

/// Replace (or insert, or with `None` remove) `path`'s diff in `files`,
/// keeping [`sort_files`] order.
pub fn merge_file(files: &mut Vec<FileDiff>, path: &str, new: Option<FileDiff>) {
    files.retain(|f| f.path != path);
    if let Some(f) = new {
        files.push(f);
        sort_files(files);
    }
}

// ---- remembered expansions ----------------------------------------------

/// An expanded range `(old_start, new_start, count)` (1-based starts).
pub type Range3 = (u32, u32, u32);

/// The `ExpandDiff` requests that re-apply `ranges` to fresh `rows`: each
/// range whose start still lies in a collapsed block with the same old/new
/// alignment, clamped to that block. Ranges that no longer fit are dropped.
pub fn reapply_plan<R: LayoutRow>(rows: &[R], ranges: &[Range3]) -> Vec<Range3> {
    let mut plan: Vec<Range3> = Vec::new();
    for &(start_old, start_new, count) in ranges {
        let hit = rows.iter().find_map(|r| {
            let (o, n, c) = r.collapsed()?;
            let inside = (o..o.saturating_add(c)).contains(&start_old);
            let aligned = start_old.checked_sub(o) == start_new.checked_sub(n);
            (inside && aligned).then(|| (start_old, start_new, count.min(o + c - start_old)))
        });
        if let Some(r) = hit
            && r.2 > 0
            && !plan.contains(&r)
        {
            plan.push(r);
        }
    }
    plan
}

// ---- scroll anchors -------------------------------------------------------

/// What the top of the list shows, by content rather than pixels, so a
/// refetch or an expansion above can keep it in place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Anchor {
    pub path: String,
    pub old: Option<u32>,
    pub new: Option<u32>,
}

/// `(old, new)` line numbers of row `ix` of `f` (a collapsed row: its
/// first hidden lines), plus the collapsed count.
fn row_lines(f: &FileDiff, mode: DiffMode, ix: usize) -> (Option<u32>, Option<u32>, u32) {
    let of = |r: &DiffRow| {
        let c = match r.kind {
            RowKind::Collapsed { count } => count,
            _ => 1,
        };
        (r.old_line, r.new_line, c)
    };
    match mode {
        DiffMode::Unified => f.rows.get(ix).map_or((None, None, 0), of),
        DiffMode::SideBySide => match f.split.get(ix) {
            Some(SplitRow::Full(r)) => of(r),
            Some(SplitRow::Pair { left, right }) => (
                left.as_ref().and_then(|r| r.old_line),
                right.as_ref().and_then(|r| r.new_line),
                1,
            ),
            None => (None, None, 0),
        },
    }
}

/// The anchor for paint row `top`: the first row from there on that has a
/// line number, in the file it belongs to.
pub fn anchor_at(
    files: &[FileDiff],
    mode: DiffMode,
    rows: &[PaintRow],
    top: usize,
) -> Option<Anchor> {
    for r in rows.get(top..)? {
        let (file, lines) = match *r {
            PaintRow::Row { file, ix } => (file, Some(row_lines(files.get(file)?, mode, ix))),
            PaintRow::FileHeader { file } => (file, None),
            _ => continue,
        };
        let path = files.get(file)?.path.clone();
        match lines {
            Some((None, None, _)) => continue,
            Some((old, new, _)) => return Some(Anchor { path, old, new }),
            None => {
                return Some(Anchor {
                    path,
                    old: None,
                    new: None,
                });
            }
        }
    }
    None
}

/// The paint row that best matches `a`: in its file, the first row whose
/// line (new side preferred) reaches the anchor's, or that collapses it;
/// else the file's header (or first row).
pub fn find_anchor(
    files: &[FileDiff],
    mode: DiffMode,
    rows: &[PaintRow],
    a: &Anchor,
) -> Option<usize> {
    let file_ix = files.iter().position(|f| f.path == a.path)?;
    let f = &files[file_ix];
    let mut first = None;
    for (i, r) in rows.iter().enumerate() {
        match *r {
            PaintRow::FileHeader { file } if file == file_ix => {
                first.get_or_insert(i);
            }
            PaintRow::Row { file, ix } if file == file_ix => {
                first.get_or_insert(i);
                let (old, new, count) = row_lines(f, mode, ix);
                let reach = |line: Option<u32>, want: Option<u32>| match (line, want) {
                    (Some(l), Some(w)) => Some(l.saturating_add(count.saturating_sub(1)) >= w),
                    _ => None,
                };
                let hit = reach(new, a.new).or_else(|| reach(old, a.old));
                if hit == Some(true) {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    first
}

/// The status of `path` in the session's changed files.
pub fn status_of<'a>(files: &'a [ChangedFile], path: &str) -> Option<&'a FileStatus> {
    files.iter().find(|f| f.path == path).map(|f| &f.status)
}

/// Header label: `"old → new"` for a rename, else the path.
pub fn path_label(f: &FileDiff) -> String {
    match (&f.old_path, &f.status) {
        (Some(old), _) if old != &f.path => format!("{old} → {}", f.path),
        (_, FileStatus::Renamed { from }) if from != &f.path => format!("{from} → {}", f.path),
        _ => f.path.clone(),
    }
}

/// One hunk of a file in a layout: the row it starts at (its header, or
/// the first row after a folded block) and its removed and added lines,
/// in order (the same in both layouts).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HunkKey {
    pub start: usize,
    pub removed: Vec<String>,
    pub added: Vec<String>,
}

impl HunkKey {
    fn changes(&self) -> (&[String], &[String]) {
        (&self.removed, &self.added)
    }
}

/// The hunks of `f` in `mode` that change something, in order.
pub fn hunk_keys(f: &FileDiff, mode: DiffMode) -> Vec<HunkKey> {
    #[derive(Default)]
    struct Acc {
        out: Vec<HunkKey>,
        cur: Option<HunkKey>,
    }
    impl Acc {
        fn flush(&mut self) {
            if let Some(h) = self.cur.take()
                && !(h.removed.is_empty() && h.added.is_empty())
            {
                self.out.push(h);
            }
        }
        /// One row (a split pair: each of its cells) at layout row `ix`.
        fn row(&mut self, ix: usize, r: &DiffRow) {
            match r.kind {
                RowKind::Collapsed { .. } => return self.flush(),
                RowKind::HunkHeader => self.flush(),
                _ => {}
            }
            let h = self.cur.get_or_insert_with(|| HunkKey {
                start: ix,
                removed: Vec::new(),
                added: Vec::new(),
            });
            match r.kind {
                RowKind::Added => h.added.push(r.text.clone()),
                RowKind::Removed => h.removed.push(r.text.clone()),
                _ => {}
            }
        }
    }
    let mut acc = Acc::default();
    match mode {
        DiffMode::Unified => {
            for (ix, r) in f.rows.iter().enumerate() {
                acc.row(ix, r);
            }
        }
        DiffMode::SideBySide => {
            for (ix, r) in f.split.iter().enumerate() {
                match r {
                    SplitRow::Full(r) => acc.row(ix, r),
                    // Old side first, like the unified layout.
                    SplitRow::Pair { left, right } => {
                        for r in left.iter().chain(right.iter()) {
                            acc.row(ix, r);
                        }
                    }
                }
            }
        }
    }
    acc.flush();
    acc.out
}

/// Where Follow mode scrolls a file's diff: the start row (in `new`'s
/// rows for `mode`) of the first hunk whose changes `old` (the same file
/// as last loaded) didn't have, i.e. the most recently changed one. Falls
/// back to the first hunk when there is nothing to compare with or no
/// hunk is new; `None` without hunks.
pub fn newest_hunk(old: Option<&FileDiff>, new: &FileDiff, mode: DiffMode) -> Option<usize> {
    let hunks = hunk_keys(new, mode);
    let first = hunks.first().map(|h| h.start);
    let Some(old) = old else { return first };
    // The old diff may be in the other layout (a layout toggle since).
    let seen: Vec<HunkKey> = [DiffMode::Unified, DiffMode::SideBySide]
        .into_iter()
        .flat_map(|m| hunk_keys(old, m))
        .collect();
    hunks
        .iter()
        .find(|h| !seen.iter().any(|o| o.changes() == h.changes()))
        .map(|h| h.start)
        .or(first)
}

/// Status badge text.
pub fn status_label(status: &FileStatus) -> &'static str {
    match status {
        FileStatus::Added => "Added",
        FileStatus::Modified => "Modified",
        FileStatus::Deleted => "Deleted",
        FileStatus::Renamed { .. } => "Renamed",
        FileStatus::Untracked => "New",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibe_proto::Span;

    fn row(kind: RowKind, old: Option<u32>, new: Option<u32>, text: &str) -> DiffRow {
        DiffRow {
            kind,
            old_line: old,
            new_line: new,
            text: text.into(),
            highlights: Vec::<Span>::new(),
        }
    }
    fn ctx(o: u32, n: u32) -> DiffRow {
        row(RowKind::Context, Some(o), Some(n), "ctx")
    }
    fn hunk() -> DiffRow {
        row(RowKind::HunkHeader, None, None, "@@ -1,2 +1,2 @@")
    }
    fn file(rows: Vec<DiffRow>, split: Vec<SplitRow>) -> FileDiff {
        FileDiff {
            path: "a.rs".into(),
            old_path: None,
            status: FileStatus::Modified,
            rows,
            binary: false,
            split,
            too_large: false,
            old_no_newline_at_eof: false,
            new_no_newline_at_eof: false,
        }
    }
    fn texts(rows: &[DiffRow]) -> Vec<String> {
        rows.iter()
            .map(|r| match r.kind {
                RowKind::Collapsed { count } => {
                    format!("C{}+{count}/{}", r.old_line.unwrap(), r.new_line.unwrap())
                }
                _ => format!("{}/{}", r.old_line.unwrap(), r.new_line.unwrap()),
            })
            .collect()
    }

    #[test]
    fn flattens_unified_rows_in_order() {
        let f = file(
            vec![hunk(), ctx(1, 1), row(RowKind::Removed, Some(2), None, "a")],
            vec![],
        );
        let rows = flatten(&[f], DiffMode::Unified, false, |_| false);
        assert_eq!(
            rows,
            [
                PaintRow::Row { file: 0, ix: 0 },
                PaintRow::Row { file: 0, ix: 1 },
                PaintRow::Row { file: 0, ix: 2 },
            ]
        );
    }

    fn add(n: u32, t: &str) -> DiffRow {
        row(RowKind::Added, None, Some(n), t)
    }
    fn del(o: u32, t: &str) -> DiffRow {
        row(RowKind::Removed, Some(o), None, t)
    }

    #[test]
    fn hunk_keys_split_on_headers_and_folds() {
        let h2 = row(RowKind::HunkHeader, None, None, "@@ -9,2 +9,2 @@");
        let f = file(
            vec![
                hunk(),
                ctx(1, 1),
                del(2, "old"),
                add(2, "new"),
                collapsed_row(3, 3, 5),
                h2,
                ctx(9, 9),
                add(10, "more"),
                // A hunk with no changes left is no hunk.
                row(RowKind::HunkHeader, None, None, "@@ -20 +20 @@"),
                ctx(20, 20),
            ],
            vec![],
        );
        let keys = hunk_keys(&f, DiffMode::Unified);
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0].start, 0);
        assert_eq!(keys[0].removed, ["old"]);
        assert_eq!(keys[0].added, ["new"]);
        assert_eq!(keys[1].start, 5);
        assert_eq!(keys[1].added, ["more"]);
    }

    #[test]
    fn newest_hunk_is_the_one_that_changed() {
        let h2 = || row(RowKind::HunkHeader, None, None, "@@ -9,2 +9,2 @@");
        let before = file(
            vec![hunk(), del(1, "a"), add(1, "b"), h2(), add(9, "x")],
            vec![],
        );
        let after = file(
            vec![
                hunk(),
                del(1, "a"),
                add(1, "b"),
                h2(),
                add(9, "x"),
                add(10, "y"),
            ],
            vec![],
        );
        assert_eq!(
            newest_hunk(Some(&before), &after, DiffMode::Unified),
            Some(3),
            "the second hunk grew"
        );
        // Nothing to compare with, or nothing new: the first hunk.
        assert_eq!(newest_hunk(None, &after, DiffMode::Unified), Some(0));
        assert_eq!(
            newest_hunk(Some(&after), &after, DiffMode::Unified),
            Some(0)
        );
        assert_eq!(
            newest_hunk(None, &file(vec![], vec![]), DiffMode::Unified),
            None
        );
        // The old diff in the other layout still counts.
        let pair = |l: Option<DiffRow>, r: Option<DiffRow>| SplitRow::Pair { left: l, right: r };
        let split_after = file(
            vec![],
            vec![
                SplitRow::Full(hunk()),
                pair(Some(del(1, "a")), Some(add(1, "b"))),
                SplitRow::Full(h2()),
                pair(None, Some(add(9, "x"))),
                pair(None, Some(add(10, "y"))),
            ],
        );
        assert_eq!(
            newest_hunk(Some(&before), &split_after, DiffMode::SideBySide),
            Some(2)
        );
    }

    #[test]
    fn every_hunk_header_is_kept() {
        let h2 = row(RowKind::HunkHeader, None, None, "@@ -9,2 +9,2 @@");
        let f = file(
            vec![hunk(), ctx(1, 1), collapsed_row(2, 2, 7), h2, ctx(9, 9)],
            vec![],
        );
        let rows = flatten(std::slice::from_ref(&f), DiffMode::Unified, false, |_| {
            false
        });
        assert_eq!(rows.len(), 5);
    }

    #[test]
    fn headers_notices_and_folding() {
        let mut bin = file(vec![], vec![]);
        bin.binary = true;
        let mut big = file(vec![], vec![]);
        big.too_large = true;
        let empty = file(vec![], vec![]);
        let text = file(vec![hunk(), ctx(1, 1)], vec![]);
        let files = [bin, big, empty, text.clone(), text];
        let rows = flatten(&files, DiffMode::Unified, true, |f| f == 4);
        // Hidden files leave no header and no gap.
        let shown = flatten_visible(&files, DiffMode::Unified, true, |_| true, |f| f != 2);
        assert_eq!(shown, [PaintRow::FileHeader { file: 2 }]);
        assert_eq!(
            rows,
            [
                PaintRow::FileHeader { file: 0 },
                PaintRow::Notice {
                    file: 0,
                    notice: Notice::Binary
                },
                PaintRow::Gap,
                PaintRow::FileHeader { file: 1 },
                PaintRow::Notice {
                    file: 1,
                    notice: Notice::TooLarge
                },
                PaintRow::Gap,
                PaintRow::FileHeader { file: 2 },
                PaintRow::Notice {
                    file: 2,
                    notice: Notice::NoChanges
                },
                PaintRow::Gap,
                PaintRow::FileHeader { file: 3 },
                PaintRow::Row { file: 3, ix: 0 },
                PaintRow::Row { file: 3, ix: 1 },
                PaintRow::Gap,
                PaintRow::FileHeader { file: 4 },
            ]
        );
    }

    #[test]
    fn no_newline_markers_unified() {
        // Old last line removed (no newline), new last line added (no newline).
        let mut f = file(
            vec![
                hunk(),
                ctx(1, 1),
                row(RowKind::Removed, Some(2), None, "a"),
                row(RowKind::Added, None, Some(2), "b"),
            ],
            vec![],
        );
        f.old_no_newline_at_eof = true;
        f.new_no_newline_at_eof = true;
        let rows = flatten(std::slice::from_ref(&f), DiffMode::Unified, false, |_| {
            false
        });
        assert_eq!(
            rows[3],
            PaintRow::NoNewline {
                file: 0,
                old: true,
                new: false
            }
        );
        assert_eq!(
            rows[5],
            PaintRow::NoNewline {
                file: 0,
                old: false,
                new: true
            }
        );
        // Only the new side lacks it.
        f.old_no_newline_at_eof = false;
        let rows = flatten(std::slice::from_ref(&f), DiffMode::Unified, false, |_| {
            false
        });
        assert_eq!(rows.len(), 5);
        assert_eq!(
            rows[4],
            PaintRow::NoNewline {
                file: 0,
                old: false,
                new: true
            }
        );
    }

    #[test]
    fn no_newline_on_shared_context_is_one_marker() {
        let mut f = file(
            vec![hunk(), row(RowKind::Added, None, Some(1), "x"), ctx(1, 2)],
            vec![],
        );
        f.old_no_newline_at_eof = true;
        f.new_no_newline_at_eof = true;
        let rows = flatten(&[f], DiffMode::Unified, false, |_| false);
        assert_eq!(
            rows.last(),
            Some(&PaintRow::NoNewline {
                file: 0,
                old: true,
                new: true
            })
        );
        assert_eq!(rows.len(), 4);
    }

    #[test]
    fn no_newline_hidden_when_end_is_collapsed() {
        let mut f = file(
            vec![
                hunk(),
                row(RowKind::Added, None, Some(1), "x"),
                collapsed_row(1, 2, 10),
            ],
            vec![],
        );
        f.new_no_newline_at_eof = true;
        let rows = flatten(&[f], DiffMode::Unified, false, |_| false);
        assert!(!rows.iter().any(|r| matches!(r, PaintRow::NoNewline { .. })));
    }

    #[test]
    fn no_newline_markers_split() {
        let pair = |l: Option<DiffRow>, r: Option<DiffRow>| SplitRow::Pair { left: l, right: r };
        let mut f = file(
            vec![],
            vec![
                SplitRow::Full(hunk()),
                pair(
                    Some(row(RowKind::Removed, Some(1), None, "a")),
                    Some(row(RowKind::Added, None, Some(1), "b")),
                ),
                pair(None, Some(row(RowKind::Added, None, Some(2), "c"))),
            ],
        );
        f.old_no_newline_at_eof = true;
        f.new_no_newline_at_eof = true;
        let rows = flatten(&[f.clone()], DiffMode::SideBySide, false, |_| false);
        assert_eq!(
            rows,
            [
                PaintRow::Row { file: 0, ix: 0 },
                PaintRow::Row { file: 0, ix: 1 },
                PaintRow::NoNewline {
                    file: 0,
                    old: true,
                    new: false
                },
                PaintRow::Row { file: 0, ix: 2 },
                PaintRow::NoNewline {
                    file: 0,
                    old: false,
                    new: true
                },
            ]
        );
        // Same pair on both sides: one marker row.
        f.split.pop();
        let rows = flatten(&[f], DiffMode::SideBySide, false, |_| false);
        assert_eq!(
            rows.last(),
            Some(&PaintRow::NoNewline {
                file: 0,
                old: true,
                new: true
            })
        );
    }

    #[test]
    fn expand_ranges() {
        assert_eq!(expand_range(10, 12, 50, Expand::All), (10, 12, 50));
        assert_eq!(expand_range(10, 12, 50, Expand::Top(20)), (10, 12, 20));
        assert_eq!(expand_range(10, 12, 50, Expand::Bottom(20)), (40, 42, 20));
        assert_eq!(expand_range(10, 12, 5, Expand::Top(20)), (10, 12, 5));
        assert_eq!(expand_range(10, 12, 5, Expand::Bottom(20)), (10, 12, 5));
    }

    #[test]
    fn splice_whole_block() {
        let mut rows = vec![ctx(1, 1), collapsed_row(2, 2, 3), ctx(5, 5)];
        let got = vec![ctx(2, 2), ctx(3, 3), ctx(4, 4)];
        assert!(splice_expanded(&mut rows, 2, 2, got));
        assert_eq!(texts(&rows), ["1/1", "2/2", "3/3", "4/4", "5/5"]);
    }

    #[test]
    fn splice_top_and_bottom_parts_leave_smaller_blocks() {
        let mut rows = vec![collapsed_row(10, 20, 50)];
        // Top 2.
        assert!(splice_expanded(
            &mut rows,
            10,
            20,
            vec![ctx(10, 20), ctx(11, 21)]
        ));
        assert_eq!(texts(&rows), ["10/20", "11/21", "C12+48/22"]);
        // Bottom 2 of what's left (lines 58, 59).
        let (o, n, c) = rows[2].collapsed().unwrap();
        let (o, n, k) = expand_range(o, n, c, Expand::Bottom(2));
        assert_eq!((o, n, k), (58, 68, 2));
        assert!(splice_expanded(
            &mut rows,
            o,
            n,
            vec![ctx(58, 68), ctx(59, 69)]
        ));
        assert_eq!(
            texts(&rows),
            ["10/20", "11/21", "C12+46/22", "58/68", "59/69"]
        );
        // Middle.
        assert!(splice_expanded(&mut rows, 30, 40, vec![ctx(30, 40)]));
        assert_eq!(
            texts(&rows),
            [
                "10/20",
                "11/21",
                "C12+18/22",
                "30/40",
                "C31+27/41",
                "58/68",
                "59/69"
            ]
        );
    }

    #[test]
    fn splice_rejects_stale_or_misaligned_ranges() {
        let mut rows = vec![ctx(1, 1), collapsed_row(2, 3, 3)];
        let before = texts(&rows);
        assert!(
            !splice_expanded(&mut rows, 9, 10, vec![ctx(9, 10)]),
            "outside"
        );
        assert!(
            !splice_expanded(&mut rows, 2, 2, vec![ctx(2, 2)]),
            "misaligned"
        );
        assert!(
            !splice_expanded(&mut rows, 2, 3, vec![]),
            "nothing returned"
        );
        assert_eq!(texts(&rows), before);
        // More rows than the block holds: clamped to the block.
        assert!(splice_expanded(
            &mut rows,
            2,
            3,
            vec![ctx(2, 3), ctx(3, 4), ctx(4, 5), ctx(5, 6)]
        ));
        assert_eq!(texts(&rows), ["1/1", "2/3", "3/4", "4/5"]);
    }

    #[test]
    fn splice_split_rows() {
        let pair = |o, n| SplitRow::Pair {
            left: Some(ctx(o, n)),
            right: Some(ctx(o, n)),
        };
        let mut rows = vec![SplitRow::make_collapsed(1, 1, 2), pair(3, 3)];
        assert!(splice_expanded(
            &mut rows,
            1,
            1,
            vec![pair(1, 1), pair(2, 2)]
        ));
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(|r| r.collapsed().is_none()));
    }

    #[test]
    fn stats_count_changed_lines_in_both_layouts() {
        let u = file(
            vec![
                hunk(),
                ctx(1, 1),
                row(RowKind::Removed, Some(2), None, "a"),
                row(RowKind::Added, None, Some(2), "b"),
                row(RowKind::Added, None, Some(3), "c"),
            ],
            vec![],
        );
        assert_eq!(file_stats(&u), (2, 1));
        let s = file(
            vec![],
            vec![
                SplitRow::Full(hunk()),
                SplitRow::Pair {
                    left: Some(row(RowKind::Removed, Some(2), None, "a")),
                    right: Some(row(RowKind::Added, None, Some(2), "b")),
                },
                SplitRow::Pair {
                    left: None,
                    right: Some(row(RowKind::Added, None, Some(3), "c")),
                },
                SplitRow::Pair {
                    left: Some(ctx(3, 4)),
                    right: Some(ctx(3, 4)),
                },
            ],
        );
        assert_eq!(file_stats(&s), (2, 1));
    }

    #[test]
    fn gutters_fit_the_largest_line_number() {
        assert_eq!(gutter_digits(0), MIN_GUTTER_DIGITS);
        assert_eq!(gutter_digits(9), 3);
        assert_eq!(gutter_digits(999), 3);
        assert_eq!(gutter_digits(1000), 4);
        assert_eq!(gutter_digits(123_456), 6);
        // A collapsed block counts up to its last hidden line.
        let f = file(vec![ctx(1, 1), collapsed_row(2, 2, 9998)], vec![]);
        assert_eq!(max_line_number(&[f]), 9999);
        let f = file(
            vec![],
            vec![SplitRow::Pair {
                left: Some(ctx(1500, 7)),
                right: None,
            }],
        );
        assert_eq!(max_line_number(&[f]), 1500);
    }

    #[test]
    fn widest_line_ignores_markers_and_expands_tabs() {
        let f = file(
            vec![
                row(RowKind::HunkHeader, None, None, &"@".repeat(200)),
                row(RowKind::Context, Some(1), Some(1), "\tab"),
                row(RowKind::Added, None, Some(2), "hello"),
            ],
            vec![],
        );
        assert_eq!(max_columns(&[f]), 6);
    }

    fn changed(path: &str, a: u32, d: u32) -> ChangedFile {
        ChangedFile {
            path: path.into(),
            status: FileStatus::Modified,
            additions: a,
            deletions: d,
            agents: vec![],
            uncertain: false,
            stamp: 0,
        }
    }

    #[test]
    fn signatures_detect_changes_to_the_watched_file() {
        let before = [changed("a", 1, 0), changed("b", 2, 2)];
        let other_moved = [changed("a", 1, 0), changed("b", 3, 2)];
        assert_eq!(
            signature(&before, Some("a")),
            signature(&other_moved, Some("a"))
        );
        assert_ne!(signature(&before, None), signature(&other_moved, None));
        let a_moved = [changed("a", 1, 1), changed("b", 2, 2)];
        assert_ne!(
            signature(&before, Some("a")),
            signature(&a_moved, Some("a"))
        );
        // Order doesn't matter; disappearing does.
        let reordered = [changed("b", 2, 2), changed("a", 1, 0)];
        assert_eq!(signature(&before, None), signature(&reordered, None));
        assert_ne!(signature(&before, Some("a")), signature(&[], Some("a")));
    }

    #[test]
    fn same_counts_different_stamp_is_a_change() {
        // Re-editing a line (+1 −1 again) or re-saving an image (0/0).
        let mut a = changed("a.rs", 1, 1);
        a.stamp = 10;
        let mut b = a.clone();
        b.stamp = 11;
        assert_ne!(
            signature(&[a.clone()], Some("a.rs")),
            signature(&[b], Some("a.rs"))
        );
        let mut img = changed("logo.png", 0, 0);
        img.stamp = 5;
        let mut img2 = img.clone();
        img2.stamp = 6;
        assert_ne!(signature(&[img], None), signature(&[img2], None));
    }

    #[test]
    fn changed_paths_lists_new_changed_and_removed() {
        let mut a2 = changed("a", 1, 0);
        a2.stamp = 9;
        let old = signature(
            &[changed("a", 1, 0), changed("b", 1, 0), changed("c", 2, 0)],
            None,
        );
        let new = signature(&[a2, changed("c", 2, 0), changed("d", 1, 0)], None);
        let (refetch, removed) = changed_paths(&old, &new);
        assert_eq!(refetch, ["a", "d"]);
        assert_eq!(removed, ["b"]);
        assert_eq!(changed_paths(&new, &new), (vec![], vec![]));
    }

    #[test]
    fn refresh_plan_batches_up_to_twenty_paths() {
        let paths = |n: usize| (0..n).map(|i| format!("f{i}")).collect::<Vec<_>>();
        assert_eq!(plan_refresh(vec![]), Refresh::Nothing);
        assert_eq!(plan_refresh(paths(3)), Refresh::Paths(paths(3)));
        assert_eq!(plan_refresh(paths(20)), Refresh::Paths(paths(20)));
        assert_eq!(plan_refresh(paths(21)), Refresh::Everything);
    }

    #[test]
    fn merge_file_replaces_inserts_and_removes_in_order() {
        let named = |p: &str, n: u32| {
            let mut f = file(vec![ctx(n, n)], vec![]);
            f.path = p.into();
            f
        };
        let mut files = vec![named("B.rs", 1), named("c.rs", 1)];
        merge_file(&mut files, "a.rs", Some(named("a.rs", 1)));
        merge_file(&mut files, "c.rs", Some(named("c.rs", 7)));
        let paths: Vec<_> = files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["a.rs", "B.rs", "c.rs"]);
        assert_eq!(files[2].rows[0].old_line, Some(7));
        merge_file(&mut files, "B.rs", None);
        assert_eq!(files.len(), 2);
    }

    #[test]
    fn reapply_plan_keeps_ranges_that_still_fit() {
        // Fresh rows after a refetch: one block 10..60 (new 12..62).
        let rows = vec![ctx(1, 1), collapsed_row(10, 12, 50), ctx(60, 62)];
        let ranges = [
            (10, 12, 20), // top of the block: fits
            (40, 42, 30), // runs past the block's end: clamped to 20
            (5, 5, 3),    // now visible context: dropped
            (20, 20, 5),  // misaligned (an edit moved the new side): dropped
            (10, 12, 20), // duplicate
        ];
        assert_eq!(reapply_plan(&rows, &ranges), [(10, 12, 20), (40, 42, 20)]);
        assert!(reapply_plan::<DiffRow>(&[], &ranges).is_empty());
    }

    #[test]
    fn anchors_survive_rows_moving() {
        let f = file(
            vec![
                hunk(),
                ctx(1, 1),
                collapsed_row(2, 2, 20),
                ctx(22, 22),
                ctx(23, 23),
            ],
            vec![],
        );
        let files = vec![f];
        let rows = flatten(&files, DiffMode::Unified, true, |_| false);
        // rows: header, hunk, 1, collapsed, 22, 23
        let a = anchor_at(&files, DiffMode::Unified, &rows, 4).unwrap();
        assert_eq!((a.old, a.new), (Some(22), Some(22)));
        // The hunk header has no line: skipped to the next row.
        let h = anchor_at(&files, DiffMode::Unified, &rows, 1).unwrap();
        assert_eq!(h.new, Some(1));
        // Expand the block: line 22 is now 20 rows further down.
        let mut files2 = files.clone();
        let got: Vec<DiffRow> = (2..22).map(|l| ctx(l, l)).collect();
        assert!(splice_expanded(&mut files2[0].rows, 2, 2, got));
        let rows2 = flatten(&files2, DiffMode::Unified, true, |_| false);
        let i = find_anchor(&files2, DiffMode::Unified, &rows2, &a).unwrap();
        assert_eq!(i, 4 + 19);
        // A line inside a collapsed block anchors on the block.
        let inside = Anchor {
            path: "a.rs".into(),
            old: Some(10),
            new: Some(10),
        };
        assert_eq!(
            find_anchor(&files, DiffMode::Unified, &rows, &inside),
            Some(3)
        );
        // Unknown file: none; a header anchor: the header.
        let gone = Anchor {
            path: "zz".into(),
            old: None,
            new: None,
        };
        assert_eq!(find_anchor(&files, DiffMode::Unified, &rows, &gone), None);
        let hdr = anchor_at(&files, DiffMode::Unified, &rows, 0).unwrap();
        assert_eq!(find_anchor(&files, DiffMode::Unified, &rows, &hdr), Some(0));
    }

    #[test]
    fn labels() {
        let mut f = file(vec![], vec![]);
        assert_eq!(path_label(&f), "a.rs");
        f.old_path = Some("old.rs".into());
        assert_eq!(path_label(&f), "old.rs → a.rs");
        f.old_path = None;
        f.status = FileStatus::Renamed {
            from: "x.rs".into(),
        };
        assert_eq!(path_label(&f), "x.rs → a.rs");
        assert_eq!(status_label(&FileStatus::Untracked), "New");
        let files = [changed("a", 0, 0)];
        assert_eq!(status_of(&files, "a"), Some(&FileStatus::Modified));
        assert_eq!(status_of(&files, "b"), None);
    }

    // ---- fixtures from the real row model (vibe-diff) ----------------------

    fn real(old: &str, new: &str, mode: DiffMode) -> FileDiff {
        vibe_diff::file_diff(
            "a.rs",
            None,
            FileStatus::Modified,
            old.as_bytes(),
            new.as_bytes(),
            mode,
            &vibe_diff::DiffOptions::default(),
        )
    }

    fn numbered(n: u32) -> String {
        (1..=n).map(|i| format!("let v{i} = {i};\n")).collect()
    }

    #[test]
    fn real_diff_expands_back_to_the_whole_file() {
        let old = numbered(60);
        let new = old.replace("let v30 = 30;", "let v30 = 3000;");
        let opts = vibe_diff::DiffOptions::default();
        let td = vibe_diff::diff_text(&old, &new, &opts);
        for mode in [DiffMode::Unified, DiffMode::SideBySide] {
            let mut f = real(&old, &new, mode);
            assert_eq!(file_stats(&f), (1, 1));
            // Expand every collapsed block (top 20 first, then the rest).
            let mut rounds = 0;
            loop {
                let next = match mode {
                    DiffMode::Unified => f.rows.iter().find_map(LayoutRow::collapsed),
                    DiffMode::SideBySide => f.split.iter().find_map(LayoutRow::collapsed),
                };
                let Some((o, n, c)) = next else { break };
                let which = if rounds == 0 {
                    Expand::Top(EXPAND_STEP)
                } else {
                    Expand::All
                };
                let (o, n, k) = expand_range(o, n, c, which);
                let ok = match mode {
                    DiffMode::Unified => {
                        splice_expanded(&mut f.rows, o, n, td.expand_unified(o, n, k))
                    }
                    DiffMode::SideBySide => {
                        splice_expanded(&mut f.split, o, n, td.expand_split(o, n, k))
                    }
                };
                assert!(ok);
                rounds += 1;
                assert!(rounds < 10);
            }
            let flat = flatten(std::slice::from_ref(&f), mode, false, |_| false);
            // 59 unchanged + 1 removed + 1 added (unified) / 60 pairs (split),
            // plus the hunk header.
            let expected = match mode {
                DiffMode::Unified => 62,
                DiffMode::SideBySide => 61,
            };
            assert_eq!(flat.len(), expected, "{mode:?}");
            assert_eq!(max_line_number(&[f]), 60);
        }
    }

    #[test]
    fn real_diff_no_newline_markers() {
        let f = real("a\nb", "a\nc", DiffMode::Unified);
        assert!(f.old_no_newline_at_eof && f.new_no_newline_at_eof);
        let flat = flatten(std::slice::from_ref(&f), DiffMode::Unified, false, |_| {
            false
        });
        let markers: Vec<_> = flat
            .iter()
            .filter(|r| matches!(r, PaintRow::NoNewline { .. }))
            .collect();
        assert_eq!(markers.len(), 2, "{flat:?}");
        let f = real("a\nb", "a\nc", DiffMode::SideBySide);
        let flat = flatten(
            std::slice::from_ref(&f),
            DiffMode::SideBySide,
            false,
            |_| false,
        );
        assert_eq!(
            flat.last(),
            Some(&PaintRow::NoNewline {
                file: 0,
                old: true,
                new: true
            })
        );
    }

    #[test]
    fn real_word_diff_spans_paint_cleanly() {
        let f = real(
            "fn main() {\n    let greeting = \"hello\";\n}\n",
            "fn main() {\n    let greeting = \"howdy\";\n}\n",
            DiffMode::Unified,
        );
        let added = f.rows.iter().find(|r| r.kind == RowKind::Added).unwrap();
        let p = runs::paint(&added.text, &added.highlights);
        assert!(p.runs.iter().any(|r| r.emphasis), "word emphasis");
        assert!(p.runs.iter().any(|r| r.style != 0), "syntax");
        assert_eq!(p.runs.last().unwrap().end, p.text.len());
    }
}
