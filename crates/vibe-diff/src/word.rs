//! Word-level emphasis inside a modified line pair.

use std::ops::Range;
use std::time::{Duration, Instant};

use similar::{Algorithm, DiffTag, capture_diff_slices_deadline};

/// Lines longer than this (bytes, either side) get no word diff.
pub const MAX_WORD_DIFF_LINE: usize = 2000;

/// Line pairs less similar than this get no word diff (the whole line
/// reads as removed/added).
pub const MIN_SIMILARITY: f32 = 0.3;

/// Above this many candidate comparisons per change block, removed and
/// added lines are paired by position instead of by similarity.
const MAX_PAIRING_WORK: usize = 2500;

/// Total bytes of line pairs one diff may token-compare (pairing and
/// emphasis together). Past it, remaining lines get no word diff.
pub const WORD_DIFF_BYTE_BUDGET: usize = 2 * 1024 * 1024;

/// Wall-clock budget for all word diffing in one diff; also the deadline
/// handed to `similar`, which then settles for a coarser token diff.
pub const WORD_DIFF_TIME_BUDGET: Duration = Duration::from_millis(200);

/// Fixed cost charged per comparison so empty lines are not free.
const COMPARE_OVERHEAD: usize = 32;

/// Work budget shared by every word diff of one [`crate::TextDiff`].
#[derive(Debug)]
pub(crate) struct WordBudget {
    bytes_left: usize,
    deadline: Instant,
}

impl WordBudget {
    pub fn new() -> Self {
        Self::with(WORD_DIFF_BYTE_BUDGET, WORD_DIFF_TIME_BUDGET)
    }

    pub fn with(bytes: usize, time: Duration) -> Self {
        Self {
            bytes_left: bytes,
            deadline: Instant::now() + time,
        }
    }

    /// Reserve the cost of comparing `old` with `new`; false once spent.
    fn charge(&mut self, old: &str, new: &str) -> bool {
        let cost = old.len() + new.len() + COMPARE_OVERHEAD;
        if cost > self.bytes_left || Instant::now() >= self.deadline {
            self.bytes_left = 0;
            return false;
        }
        self.bytes_left -= cost;
        true
    }

    fn exhausted(&self) -> bool {
        self.bytes_left == 0
    }
}

/// Split a line into tokens: runs of word chars (alphanumeric or `_`),
/// runs of whitespace, and every other char on its own. Ranges are byte
/// offsets on char boundaries.
pub(crate) fn tokenize(s: &str) -> Vec<Range<usize>> {
    #[derive(PartialEq, Clone, Copy)]
    enum Class {
        Word,
        Space,
        Other,
    }
    let class = |c: char| {
        if c.is_alphanumeric() || c == '_' {
            Class::Word
        } else if c.is_whitespace() {
            Class::Space
        } else {
            Class::Other
        }
    };
    let mut out: Vec<Range<usize>> = Vec::new();
    let mut prev: Option<Class> = None;
    for (i, c) in s.char_indices() {
        let k = class(c);
        let end = i + c.len_utf8();
        match (prev, out.last_mut()) {
            (Some(p), Some(last)) if p == k && k != Class::Other => last.end = end,
            _ => out.push(i..end),
        }
        prev = Some(k);
    }
    out
}

type Emphasis = (Vec<Range<usize>>, Vec<Range<usize>>);

/// A paired removed/added line (indices into the change block) and the
/// changed byte ranges on each side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PairEmphasis {
    pub removed: usize,
    pub added: usize,
    pub old: Vec<Range<usize>>,
    pub new: Vec<Range<usize>>,
}

/// Token diff of a line pair: similarity ratio (share of non-whitespace
/// bytes in equal tokens) plus changed byte ranges on each side. `None` if
/// either line is too long or the budget is spent.
fn compare(old: &str, new: &str, budget: &mut WordBudget) -> Option<(f32, Emphasis)> {
    if old.len() > MAX_WORD_DIFF_LINE || new.len() > MAX_WORD_DIFF_LINE {
        return None;
    }
    if !budget.charge(old, new) {
        return None;
    }
    let ot = tokenize(old);
    let nt = tokenize(new);
    let os: Vec<&str> = ot.iter().map(|r| &old[r.clone()]).collect();
    let ns: Vec<&str> = nt.iter().map(|r| &new[r.clone()]).collect();

    let mut old_emph = Vec::new();
    let mut new_emph = Vec::new();
    let mut matched = 0usize;
    let ops = capture_diff_slices_deadline(Algorithm::Myers, &os, &ns, Some(budget.deadline));
    for op in ops {
        let (tag, or, nr) = op.as_tag_tuple();
        if tag == DiffTag::Equal {
            matched += or.map(|i| non_ws_len(os[i])).sum::<usize>();
            continue;
        }
        if !or.is_empty() {
            push_merged(&mut old_emph, ot[or.start].start..ot[or.end - 1].end);
        }
        if !nr.is_empty() {
            push_merged(&mut new_emph, nt[nr.start].start..nt[nr.end - 1].end);
        }
    }
    let total = non_ws_len(old) + non_ws_len(new);
    let ratio = if total == 0 {
        1.0
    } else {
        2.0 * matched as f32 / total as f32
    };
    Some((ratio, (old_emph, new_emph)))
}

fn non_ws_len(s: &str) -> usize {
    s.chars()
        .filter(|c| !c.is_whitespace())
        .map(char::len_utf8)
        .sum()
}

fn push_merged(v: &mut Vec<Range<usize>>, r: Range<usize>) {
    match v.last_mut() {
        Some(last) if last.end >= r.start => last.end = last.end.max(r.end),
        _ => v.push(r),
    }
}

/// Pair removed lines with added lines inside one change block and
/// compute their word emphasis. Pairs are order-preserving; pairs that are
/// less than [`MIN_SIMILARITY`] alike (or not compared because a line is
/// too long or the budget ran out) are left out.
///
/// Equal counts pair by position. Otherwise, when the block is small
/// enough, each removed line takes the most similar later added line
/// (greedy); big blocks fall back to position. The comparison made while
/// pairing is the one whose emphasis is returned.
pub(crate) fn pair_and_emphasize(
    removed: &[&str],
    added: &[&str],
    budget: &mut WordBudget,
) -> Vec<PairEmphasis> {
    let (r, a) = (removed.len(), added.len());
    let mut out = Vec::new();
    let mut accept = |i: usize, j: usize, (ratio, (old, new)): (f32, Emphasis)| {
        if ratio >= MIN_SIMILARITY {
            out.push(PairEmphasis {
                removed: i,
                added: j,
                old,
                new,
            });
            true
        } else {
            false
        }
    };
    if r == 0 || a == 0 {
        return out;
    }
    if r == a || r * a > MAX_PAIRING_WORK {
        for i in 0..r.min(a) {
            if budget.exhausted() {
                break;
            }
            if let Some(c) = compare(removed[i], added[i], budget) {
                accept(i, i, c);
            }
        }
        return out;
    }
    let mut next = 0;
    for (i, old) in removed.iter().enumerate() {
        if next >= a || budget.exhausted() {
            break;
        }
        let mut best: Option<(usize, (f32, Emphasis))> = None;
        for (j, new) in added.iter().enumerate().skip(next) {
            let Some(c) = compare(old, new, budget) else {
                continue;
            };
            if best.as_ref().is_none_or(|(_, b)| c.0 > b.0) {
                best = Some((j, c));
            }
        }
        if let Some((j, c)) = best
            && accept(i, j, c)
        {
            next = j + 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toks(s: &str) -> Vec<&str> {
        tokenize(s).into_iter().map(|r| &s[r]).collect()
    }

    #[test]
    fn tokenizes_words_space_punct() {
        assert_eq!(
            toks("let x_1 = foo(a, b);"),
            [
                "let", " ", "x_1", " ", "=", " ", "foo", "(", "a", ",", " ", "b", ")", ";"
            ]
        );
        assert_eq!(toks("héllo 🎉🎉"), ["héllo", " ", "🎉", "🎉"]);
        assert!(toks("").is_empty());
    }

    /// Emphasis for a single line pair with a fresh budget.
    fn word_emphasis(old: &str, new: &str) -> Option<Emphasis> {
        pair_and_emphasize(&[old], &[new], &mut WordBudget::new())
            .pop()
            .map(|p| (p.old, p.new))
    }

    fn pairs(removed: &[&str], added: &[&str]) -> Vec<(usize, usize)> {
        pair_and_emphasize(removed, added, &mut WordBudget::new())
            .into_iter()
            .map(|p| (p.removed, p.added))
            .collect()
    }

    #[test]
    fn emphasis_on_changed_word() {
        let (o, n) = word_emphasis("let x = 1;", "let x = 2;").unwrap();
        assert_eq!(o, vec![8..9]);
        assert_eq!(n, vec![8..9]);
    }

    #[test]
    fn dissimilar_lines_have_no_word_diff() {
        assert!(word_emphasis("fn main() {", "    return totally_different;").is_none());
    }

    #[test]
    fn identical_lines_have_empty_emphasis() {
        let (o, n) = word_emphasis("same", "same").unwrap();
        assert!(o.is_empty() && n.is_empty());
    }

    #[test]
    fn long_lines_skip_word_diff() {
        let long = "a ".repeat(1500);
        assert!(word_emphasis(&long, &long).is_none());
    }

    #[test]
    fn pairs_by_position_or_similarity() {
        assert_eq!(
            pairs(&["let a = 1;", "let b = 2;"], &["let a = 3;", "let b = 4;"]),
            [(0, 0), (1, 1)]
        );
        // The similar later line wins; its emphasis comes from that comparison.
        let got = pair_and_emphasize(
            &["let total = 1;"],
            &["// new comment", "let total = 2;"],
            &mut WordBudget::new(),
        );
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].removed, got[0].added), (0, 1));
        assert_eq!(got[0].old, vec![12..13]);
        assert_eq!(got[0].new, vec![12..13]);
        assert!(pairs(&["x"], &[]).is_empty());
    }

    #[test]
    fn byte_budget_stops_word_diff() {
        let lines = ["let a = 1;", "let b = 2;", "let c = 3;"];
        let changed = ["let a = 9;", "let b = 9;", "let c = 9;"];
        // Room for exactly one comparison (10 + 10 + overhead).
        let mut budget = WordBudget::with(20 + COMPARE_OVERHEAD, Duration::from_secs(5));
        let got = pair_and_emphasize(&lines, &changed, &mut budget);
        assert_eq!(got.len(), 1);
        assert!(budget.exhausted());
        // A spent budget does no more work.
        assert!(pair_and_emphasize(&lines, &changed, &mut budget).is_empty());
    }

    #[test]
    fn time_budget_stops_word_diff() {
        let mut budget = WordBudget::with(usize::MAX, Duration::ZERO);
        assert!(pair_and_emphasize(&["a b"], &["a c"], &mut budget).is_empty());
    }
}
