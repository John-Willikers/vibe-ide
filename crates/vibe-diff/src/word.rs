//! Word-level emphasis inside a modified line pair.

use std::ops::Range;

use similar::{Algorithm, DiffTag, capture_diff_slices};

/// Lines longer than this (bytes, either side) get no word diff.
pub const MAX_WORD_DIFF_LINE: usize = 2000;

/// Line pairs less similar than this get no word diff (the whole line
/// reads as removed/added).
pub const MIN_SIMILARITY: f32 = 0.3;

/// Above this many candidate comparisons per change block, removed and
/// added lines are paired by position instead of by similarity.
const MAX_PAIRING_WORK: usize = 2500;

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

/// Emphasis ranges for a removed/added line pair, or `None` when the
/// lines are too long or too dissimilar for a word diff to help.
pub(crate) fn word_emphasis(old: &str, new: &str) -> Option<Emphasis> {
    let (ratio, emph) = compare(old, new)?;
    (ratio >= MIN_SIMILARITY).then_some(emph)
}

/// Similarity in `0.0..=1.0`: share of non-whitespace bytes in equal tokens.
pub(crate) fn similarity(old: &str, new: &str) -> f32 {
    compare(old, new).map_or(0.0, |(ratio, _)| ratio)
}

/// Token diff of a line pair: similarity ratio plus changed byte ranges on
/// each side. `None` if either line is too long.
fn compare(old: &str, new: &str) -> Option<(f32, Emphasis)> {
    if old.len() > MAX_WORD_DIFF_LINE || new.len() > MAX_WORD_DIFF_LINE {
        return None;
    }
    let ot = tokenize(old);
    let nt = tokenize(new);
    let os: Vec<&str> = ot.iter().map(|r| &old[r.clone()]).collect();
    let ns: Vec<&str> = nt.iter().map(|r| &new[r.clone()]).collect();

    let mut old_emph = Vec::new();
    let mut new_emph = Vec::new();
    let mut matched = 0usize;
    for op in capture_diff_slices(Algorithm::Myers, &os, &ns) {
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

/// Pair removed lines with added lines inside one change block.
/// Returns `(removed_index, added_index)` pairs, both increasing.
///
/// Equal counts pair by position. Otherwise, when the block is small
/// enough, each removed line takes the most similar later added line
/// (greedy, order-preserving); big blocks fall back to position.
pub(crate) fn pair_lines(removed: &[&str], added: &[&str]) -> Vec<(usize, usize)> {
    let (r, a) = (removed.len(), added.len());
    if r == 0 || a == 0 {
        return Vec::new();
    }
    if r == a || r * a > MAX_PAIRING_WORK {
        return (0..r.min(a)).map(|i| (i, i)).collect();
    }
    let mut pairs = Vec::new();
    let mut next = 0;
    for (i, old) in removed.iter().enumerate() {
        if next >= a {
            break;
        }
        let best = (next..a).map(|j| (j, similarity(old, added[j]))).fold(
            None::<(usize, f32)>,
            |best, (j, s)| match best {
                Some((_, bs)) if bs >= s => best,
                _ => Some((j, s)),
            },
        );
        if let Some((j, s)) = best
            && s >= MIN_SIMILARITY
        {
            pairs.push((i, j));
            next = j + 1;
        }
    }
    pairs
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
        assert_eq!(pair_lines(&["a", "b"], &["c", "d"]), [(0, 0), (1, 1)]);
        assert_eq!(
            pair_lines(&["let total = 1;"], &["// new comment", "let total = 2;"]),
            [(0, 1)]
        );
        assert!(pair_lines(&["x"], &[]).is_empty());
    }
}
