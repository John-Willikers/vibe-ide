//! Fuzzy matching for the command palette and the file finder.
//!
//! A query matches a candidate when its characters (case-insensitive,
//! spaces ignored) appear in order. Among all the ways to place them, the
//! best-scoring one is kept (dynamic programming): matches at word starts
//! (start of text, after a space, `/`, `_`, `-`, `.`, or a lower → upper
//! case step) and runs of consecutive matches score high, gaps cost a
//! little. Paths prefer matches inside the file name.

/// A match: its score (higher is better) and the matched char indices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    pub score: i32,
    /// Indices (in chars) of the matched characters, ascending.
    pub positions: Vec<usize>,
}

// Scores after fzf's: a consecutive run keeps the bonus of the word
// start it began at, so "session" in "Go to session" beats s…e…s…s
// spread over word starts.
const MATCH: i32 = 16;
const BOUNDARY: i32 = 10;
/// The very first char of the text.
const FIRST_CHAR: i32 = 12;
/// Smallest bonus inside a run.
const CONSECUTIVE: i32 = 5;
const GAP_START: i32 = 3;
const GAP_EXTEND: i32 = 1;
const EXACT_CASE: i32 = 1;
/// Extra score for a path whose file name holds the whole match.
const BASENAME: i32 = 40;

fn is_separator(c: char) -> bool {
    matches!(c, ' ' | '/' | '\\' | '_' | '-' | '.' | ':' | '(' | '[')
}

/// Bonus for a match at `i` (given the previous char).
fn position_bonus(chars: &[char], i: usize) -> i32 {
    if i == 0 {
        return FIRST_CHAR;
    }
    let prev = chars[i - 1];
    let c = chars[i];
    let word_start = is_separator(prev) && !is_separator(c);
    let camel = prev.is_lowercase() && c.is_uppercase();
    if word_start || camel {
        BOUNDARY
    } else if prev.is_ascii_alphabetic() && c.is_ascii_digit() {
        BOUNDARY / 2
    } else {
        0
    }
}

/// Fuzzy-match `query` against `text`; `None` when it doesn't match. An
/// empty (or all-space) query matches everything with score 0.
pub fn fuzzy_match(query: &str, text: &str) -> Option<Match> {
    let q: Vec<char> = query.chars().filter(|c| !c.is_whitespace()).collect();
    if q.is_empty() {
        return Some(Match {
            score: 0,
            positions: Vec::new(),
        });
    }
    let t: Vec<char> = text.chars().collect();
    let (n, m) = (q.len(), t.len());
    if n > m {
        return None;
    }
    let lower = |c: char| c.to_lowercase().next().unwrap_or(c);
    let ql: Vec<char> = q.iter().map(|&c| lower(c)).collect();
    let tl: Vec<char> = t.iter().map(|&c| lower(c)).collect();
    // Quick reject: not a subsequence at all.
    {
        let mut it = tl.iter();
        if !ql.iter().all(|qc| it.any(|tc| tc == qc)) {
            return None;
        }
    }
    const NONE: i32 = i32::MIN / 2;
    // best[i][j]: best score with q[..=i] placed and q[i] at t[j];
    // run[i][j]: the bonus carried by the run q[i] ends; back[i][j]:
    // where q[i-1] sits in that placement.
    let mut best = vec![vec![NONE; m]; n];
    let mut run = vec![vec![0; m]; n];
    let mut back = vec![vec![usize::MAX; m]; n];
    for j in 0..m {
        if tl[j] != ql[0] {
            continue;
        }
        let bonus = position_bonus(&t, j);
        let case = if t[j] == q[0] { EXACT_CASE } else { 0 };
        // The first query char's bonus counts double (prefix matches).
        best[0][j] = MATCH + 2 * bonus + case;
        run[0][j] = bonus;
    }
    for i in 1..n {
        // Running best of best[i-1][k] + k over k <= j - 2: a gap from k
        // to j costs GAP_START + (j - k - 2) * GAP_EXTEND, so this keeps
        // the whole row linear.
        let mut gap_top = NONE;
        let mut gap_from = usize::MAX;
        for j in i..m {
            if j >= 2 {
                let k = j - 2;
                if k + 1 >= i && best[i - 1][k] != NONE {
                    let v = best[i - 1][k] + k as i32 * GAP_EXTEND;
                    if v > gap_top {
                        gap_top = v;
                        gap_from = k;
                    }
                }
            }
            if tl[j] != ql[i] {
                continue;
            }
            let own = position_bonus(&t, j);
            let case = if t[j] == q[i] { EXACT_CASE } else { 0 };
            let mut top = NONE;
            let mut from = usize::MAX;
            let mut top_run = 0;
            if gap_top != NONE {
                top = gap_top - (j as i32 - 2) * GAP_EXTEND - GAP_START + own;
                from = gap_from;
                top_run = own;
            }
            let prev = best[i - 1][j - 1];
            if prev != NONE {
                let r = own.max(run[i - 1][j - 1]).max(CONSECUTIVE);
                if prev + r > top {
                    top = prev + r;
                    from = j - 1;
                    top_run = r;
                }
            }
            if top == NONE {
                continue;
            }
            best[i][j] = top + MATCH + case;
            run[i][j] = top_run;
            back[i][j] = from;
        }
    }
    let (end, score) = best[n - 1]
        .iter()
        .enumerate()
        .filter(|(_, s)| **s != NONE)
        .max_by_key(|(j, s)| (**s, std::cmp::Reverse(*j)))
        .map(|(j, s)| (j, *s))?;
    let mut positions = vec![0; n];
    let mut j = end;
    for i in (0..n).rev() {
        positions[i] = j;
        if i > 0 {
            j = back[i][j];
        }
    }
    Some(Match { score, positions })
}

/// Fuzzy-match a `/`-separated path, preferring matches inside the file
/// name: when the whole query matches the last segment, that match wins
/// (with a bonus). Positions index the full path.
pub fn fuzzy_match_path(query: &str, path: &str) -> Option<Match> {
    let full = fuzzy_match(query, path)?;
    let Some(slash) = path.rfind('/') else {
        return Some(full);
    };
    let base_start = path[..=slash].chars().count();
    match fuzzy_match(query, &path[slash + 1..]) {
        Some(b) if !b.positions.is_empty() => {
            let base = Match {
                score: b.score + BASENAME,
                positions: b.positions.iter().map(|p| p + base_start).collect(),
            };
            Some(if base.score >= full.score { base } else { full })
        }
        _ => Some(full),
    }
}

/// Indices of `items` matching `query`, best first (ties: shorter text,
/// then the original order), with their matches.
pub fn rank<'a>(
    query: &str,
    items: impl IntoIterator<Item = &'a str>,
    path_mode: bool,
) -> Vec<(usize, Match)> {
    let mut out: Vec<(usize, usize, Match)> = items
        .into_iter()
        .enumerate()
        .filter_map(|(ix, text)| {
            let m = if path_mode {
                fuzzy_match_path(query, text)
            } else {
                fuzzy_match(query, text)
            }?;
            Some((ix, text.chars().count(), m))
        })
        .collect();
    if !query.trim().is_empty() {
        out.sort_by(|a, b| {
            b.2.score
                .cmp(&a.2.score)
                .then(a.1.cmp(&b.1))
                .then(a.0.cmp(&b.0))
        });
    }
    out.into_iter().map(|(ix, _, m)| (ix, m)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn score(q: &str, t: &str) -> i32 {
        fuzzy_match(q, t).map_or(i32::MIN, |m| m.score)
    }

    #[test]
    fn subsequence_required_case_insensitive() {
        assert!(fuzzy_match("nse", "New session").is_some());
        assert!(fuzzy_match("NEWS", "New session").is_some());
        assert!(fuzzy_match("xyz", "New session").is_none());
        assert!(fuzzy_match("sn", "ns").is_none(), "order matters");
        assert!(fuzzy_match("toolong", "tool").is_none());
    }

    #[test]
    fn empty_query_matches_everything() {
        let m = fuzzy_match("  ", "anything").unwrap();
        assert_eq!(m.score, 0);
        assert!(m.positions.is_empty());
    }

    #[test]
    fn spaces_in_the_query_are_ignored() {
        let m = fuzzy_match("new ses", "New session").unwrap();
        assert_eq!(m.positions, [0, 1, 2, 4, 5, 6]);
    }

    #[test]
    fn positions_prefer_word_starts_and_runs() {
        // "ts" should land on Toggle + Sidebar, not inside "toggle".
        let m = fuzzy_match("ts", "Toggle sidebar").unwrap();
        assert_eq!(m.positions, [0, 7]);
        // A run beats scattered letters.
        let m = fuzzy_match("set", "Open settings").unwrap();
        assert_eq!(m.positions, [5, 6, 7]);
    }

    #[test]
    fn word_start_beats_mid_word() {
        assert!(score("ts", "Toggle Sidebar") > score("ts", "Tests"));
        assert!(score("ex", "Toggle explorer") > score("ex", "Next session"));
        // camelCase steps count as word starts.
        assert!(score("fb", "fooBar") > score("fb", "fabric"));
    }

    #[test]
    fn prefix_and_consecutive_win() {
        assert!(score("sess", "Session settings") > score("sess", "Go to session"));
        assert!(score("sess", "Go to session") > score("sess", "Stop each step s"));
        assert!(score("term", "Focus terminal") > score("term", "Toggle diff layout reset mode"));
    }

    #[test]
    fn ranking_orders_by_score_then_length_then_order() {
        let items = [
            "Toggle explorer",
            "Open settings",
            "Show command palette",
            "Switch to Console",
            "Open project…",
        ];
        let names = |q: &str| -> Vec<&str> {
            rank(q, items.iter().copied(), false)
                .iter()
                .map(|(ix, _)| items[*ix])
                .collect()
        };
        // Equal scores and lengths: the original order.
        assert_eq!(&names("op")[..2], ["Open settings", "Open project…"]);
        assert_eq!(names("opr")[0], "Open project…");
        assert_eq!(names("stc")[0], "Switch to Console");
        assert_eq!(names("scp")[0], "Show command palette");
        // No query: everything, in the original order.
        let all = rank("", items.iter().copied(), false);
        assert_eq!(
            all.iter().map(|(ix, _)| *ix).collect::<Vec<_>>(),
            [0, 1, 2, 3, 4]
        );
    }

    #[test]
    fn paths_prefer_the_file_name() {
        let m = fuzzy_match_path("main", "src/main.rs").unwrap();
        assert_eq!(m.positions, [4, 5, 6, 7]);
        let files = ["main/src/lib.rs", "src/main.rs", "docs/maintainers.md"];
        let r = rank("main", files.iter().copied(), true);
        assert_eq!(files[r[0].0], "src/main.rs");
        // Directory letters still match when the name alone can't.
        let m = fuzzy_match_path("srcmain", "src/main.rs").unwrap();
        assert_eq!(m.positions, [0, 1, 2, 4, 5, 6, 7]);
        assert!(fuzzy_match_path("zzz", "src/main.rs").is_none());
    }

    #[test]
    fn long_texts_stay_fast() {
        let path = "a/".repeat(200) + "needle.rs";
        let started = std::time::Instant::now();
        for _ in 0..200 {
            assert!(fuzzy_match_path("needle", &path).is_some());
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn unicode_is_indexed_by_char() {
        let m = fuzzy_match("pr", "Open project…").unwrap();
        assert_eq!(m.positions, [5, 6]);
        let m = fuzzy_match("é", "café au lait").unwrap();
        assert_eq!(m.positions, [3]);
    }
}
