//! GUI-independent diff row model for Vibe IDE.
//!
//! The daemon diffs a session's files against their base and ships rows
//! plus highlight spans to the GUI; this crate is that pure logic (no GUI,
//! no async):
//!
//! 1. [`diff_text`] — line diff (imara-diff Histogram), grouped into hunks
//!    with [`DiffOptions::context`] lines; unchanged runs outside hunks
//!    become collapsed blocks. Modified line pairs get word-level emphasis
//!    (similar, on word/space/punctuation tokens), and both whole files
//!    are syntax-highlighted once ([`highlight()`], tree-sitter).
//! 2. [`TextDiff::to_unified`] / [`TextDiff::to_split`] — wire rows
//!    ([`vibe_proto::DiffRow`] / [`vibe_proto::SplitRow`]).
//! 3. [`TextDiff::expand_unified`] / [`TextDiff::expand_split`] — the rows
//!    hidden behind a `Collapsed` row, for the GUI's "⋯ N unchanged lines".
//!    A `Collapsed` row carries its first hidden line (1-based) in
//!    `old_line` / `new_line` and the length in `count`.
//! 4. [`file_diff`] — bytes in, [`vibe_proto::FileDiff`] out, with the
//!    binary / huge / too-large guards.
//!
//! ## Spans
//! `DiffRow::highlights` holds syntax spans (`emphasis: false`, `style` from
//! [`style`]) followed by word-diff spans (`emphasis: true`, `style: 0`).
//! Offsets are bytes into `DiffRow::text`, always on char boundaries.
//! Removed rows and the left column use old-file syntax; added rows, the
//! right column, and unified context rows use new-file syntax.
//!
//! ## Guards
//! - Binary: a NUL byte in the first [`BINARY_SNIFF_BYTES`] of either side
//!   → `FileDiff { binary: true }` with no rows.
//! - Too large: either side over [`TOO_LARGE_BYTES`] → `FileDiff { too_large:
//!   true }` with no rows (the GUI shows "File too large to diff").
//! - Huge: either side over [`HUGE_BYTES`] or [`HUGE_LINES`] → rows, but no
//!   syntax or word-diff spans.
//! - Work bounds: highlighting stops after [`HIGHLIGHT_TIMEOUT`] per side
//!   (no spans for that side) and a highlighter panic is caught (no spans);
//!   word diffing shares a [`WORD_DIFF_BYTE_BUDGET`] / [`WORD_DIFF_TIME_BUDGET`]
//!   per diff, after which remaining lines get no emphasis.
//!
//! All of this is blocking CPU work: from async code, run it on
//! `spawn_blocking`.

mod diff;
mod highlight;
mod layout;
mod render;
mod text;
mod word;

pub use diff::{
    Block, DiffOptions, HUGE_BYTES, HUGE_LINES, Hunk, HunkLine, TOO_LARGE_BYTES, TextDiff,
    all_added, all_removed, diff_text,
};
pub use highlight::{
    HIGHLIGHT_TIMEOUT, Language, LineSpans, highlight, highlight_opt, highlight_with_timeout, style,
};
pub use layout::{to_split, to_unified};
pub use render::{render_split_for_test, render_unified_for_test};
pub use word::{MAX_WORD_DIFF_LINE, MIN_SIMILARITY, WORD_DIFF_BYTE_BUDGET, WORD_DIFF_TIME_BUDGET};

use vibe_proto::{DiffMode, FileDiff, FileStatus};

/// How many leading bytes are checked for NUL by [`is_binary`].
pub const BINARY_SNIFF_BYTES: usize = 8 * 1024;

/// True if a NUL byte appears in the first [`BINARY_SNIFF_BYTES`].
pub fn is_binary(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(BINARY_SNIFF_BYTES)].contains(&0)
}

/// Diff one file's two versions into a wire [`FileDiff`] laid out for
/// `mode`. Pass empty bytes for the missing side of an added or deleted
/// file. Non-UTF-8 text is converted lossily. When `opts.language` is
/// `None` the language is guessed from `path`.
///
/// This is CPU-bound, blocking work (tens of milliseconds for a 10k-line
/// file, bounded by [`HIGHLIGHT_TIMEOUT`] per side plus
/// [`WORD_DIFF_TIME_BUDGET`]) and may spawn short-lived threads. From async
/// code call it inside `tokio::task::spawn_blocking`, never directly on a
/// runtime worker. The same applies to [`diff_text`].
pub fn file_diff(
    path: &str,
    old_path: Option<&str>,
    status: FileStatus,
    old: &[u8],
    new: &[u8],
    mode: DiffMode,
    opts: &DiffOptions,
) -> FileDiff {
    let mut fd = FileDiff {
        path: path.to_owned(),
        old_path: old_path.map(str::to_owned),
        status,
        rows: Vec::new(),
        binary: false,
        split: Vec::new(),
        too_large: false,
        old_no_newline_at_eof: false,
        new_no_newline_at_eof: false,
    };
    if is_binary(old) || is_binary(new) {
        fd.binary = true;
        return fd;
    }
    if old.len() > TOO_LARGE_BYTES || new.len() > TOO_LARGE_BYTES {
        fd.too_large = true;
        return fd;
    }
    let mut opts = opts.clone();
    if opts.language.is_none() {
        opts.language = Language::from_path(path);
    }
    let old = String::from_utf8_lossy(old);
    let new = String::from_utf8_lossy(new);
    let td = diff_text(&old, &new, &opts);
    fd.old_no_newline_at_eof = td.old_no_newline_at_eof();
    fd.new_no_newline_at_eof = td.new_no_newline_at_eof();
    match mode {
        DiffMode::Unified => fd.rows = td.to_unified(),
        DiffMode::SideBySide => fd.split = td.to_split(),
    }
    fd
}
