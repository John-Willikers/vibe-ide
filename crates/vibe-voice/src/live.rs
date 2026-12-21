//! Live dictation: words appear while the user speaks.
//!
//! While recording, the audio of the current *window* (from the end of the
//! last committed text to now) is transcribed about once a second; the
//! result is shown as provisional "ghost" text. To keep each pass short on
//! long dictation, text is *committed* (made final) in pieces:
//!
//! - a segment ending a sentence (`.`, `?`, `!`) that came out the same in
//!   two passes in a row and ended a moment before the window's end (the
//!   speaker paused) is committed;
//! - once the window exceeds [`LiveConfig::max_window`], everything but the
//!   last segment is committed (or all of it, cut at the window's end).
//!
//! The next window starts [`LiveConfig::overlap`] before the cut so a word
//! straddling it isn't chopped; the words this repeats are removed again
//! ([`strip_overlap`]). On stop, only the last window is transcribed for
//! the final text.
//!
//! This module is pure bookkeeping on sample offsets and strings; the
//! caller runs whisper ([`Transcriber::segments`](crate::Transcriber::segments))
//! on a background thread, never two passes at once.

use std::ops::Range;
use std::time::Duration;

use crate::recording::SAMPLE_RATE;
use crate::transcribe::Segment;

/// Tuning for [`LiveDictation`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LiveConfig {
    /// Run a pass at most this often.
    pub interval: Duration,
    /// ... and only once this much new audio arrived.
    pub min_new: Duration,
    /// Commit (part of) the window once it is longer than this.
    pub max_window: Duration,
    /// The next window re-hears this much of the committed audio.
    pub overlap: Duration,
    /// A sentence counts as finished once this much audio followed it.
    pub settle: Duration,
}

impl Default for LiveConfig {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(1),
            min_new: Duration::from_millis(500),
            max_window: Duration::from_secs(20),
            overlap: Duration::from_secs(1),
            settle: Duration::from_millis(1200),
        }
    }
}

fn samples(d: Duration) -> usize {
    (d.as_secs_f64() * f64::from(SAMPLE_RATE)) as usize
}

/// What a pass changed: text to commit (append as final text) and the new
/// ghost text (replaces the old ghost).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Update {
    pub commit: String,
    pub ghost: String,
}

/// The state of one live dictation (one recording).
#[derive(Debug, Clone)]
pub struct LiveDictation {
    cfg: LiveConfig,
    /// First sample of the current window.
    window_start: usize,
    /// Everything committed so far.
    committed: String,
    /// The window starts inside committed audio: strip repeated words.
    overlap_pending: bool,
    /// The last pass's segment texts (normalized) for this window.
    prev: Vec<String>,
    /// Captured samples when the last pass started.
    last_run_at: usize,
    /// The current ghost text.
    ghost: String,
}

impl LiveDictation {
    pub fn new(cfg: LiveConfig) -> Self {
        Self {
            cfg,
            window_start: 0,
            committed: String::new(),
            overlap_pending: false,
            prev: Vec::new(),
            last_run_at: 0,
            ghost: String::new(),
        }
    }

    /// The tuning in use.
    pub fn config(&self) -> &LiveConfig {
        &self.cfg
    }

    /// Text committed so far.
    pub fn committed(&self) -> &str {
        &self.committed
    }

    /// The current ghost text.
    pub fn ghost(&self) -> &str {
        &self.ghost
    }

    /// Scheduling: the audio range to transcribe now, given `captured`
    /// samples so far and whether a pass is `running` (never two at once:
    /// a busy tick is skipped). Call [`Self::started`] when running it.
    pub fn next_pass(&self, captured: usize, running: bool) -> Option<Range<usize>> {
        let min_new = samples(self.cfg.min_new);
        if running
            || captured < self.window_start + min_new
            || captured < self.last_run_at + min_new
        {
            return None;
        }
        Some(self.window_start..captured)
    }

    /// A pass over `range` started.
    pub fn started(&mut self, range: &Range<usize>) {
        self.last_run_at = range.end;
    }

    /// A pass over `range` produced `segments` (offsets relative to
    /// `range.start`). A pass for an older window is ignored.
    pub fn on_partial(&mut self, range: Range<usize>, mut segments: Vec<Segment>) -> Update {
        if range.start != self.window_start {
            return Update {
                commit: String::new(),
                ghost: self.ghost.clone(),
            };
        }
        let len = range.len();
        if self.overlap_pending {
            strip_overlap(&self.committed, &mut segments, samples(self.cfg.overlap));
        }
        let norm: Vec<String> = segments.iter().map(|s| normalize(&s.text)).collect();
        let settle = samples(self.cfg.settle);

        // A finished, stable sentence: the longest such prefix.
        let stable = (0..segments.len())
            .rev()
            .find(|&i| {
                let s = &segments[i];
                ends_sentence(&s.text)
                    && s.end + settle <= len
                    && self.prev.len() > i
                    && self.prev[..=i] == norm[..=i]
            })
            .map(|i| (i + 1, segments[i].end));
        // Or the window grew too long.
        let forced = (len > samples(self.cfg.max_window) && !segments.is_empty()).then(|| {
            if segments.len() >= 2 {
                let k = segments.len() - 1;
                (k, segments[k - 1].end)
            } else {
                (1, len)
            }
        });
        let Some((k, cut)) = stable.or(forced) else {
            self.prev = norm;
            self.ghost = join(&segments);
            return Update {
                commit: String::new(),
                ghost: self.ghost.clone(),
            };
        };
        let commit = join(&segments[..k]);
        self.ghost = join(&segments[k..]);
        append(&mut self.committed, &commit);
        let overlap = samples(self.cfg.overlap);
        let cut = cut.clamp(1, len);
        // Start a little before the cut (a word may straddle it).
        self.window_start += if cut > overlap { cut - overlap } else { cut };
        self.overlap_pending = cut > overlap;
        self.prev.clear();
        // The ghost now belongs to a window that hasn't run yet; it stays
        // on screen until the next pass replaces it.
        Update {
            commit,
            ghost: self.ghost.clone(),
        }
    }

    /// The audio the final pass must transcribe once `total` samples
    /// were recorded.
    pub fn final_range(&self, total: usize) -> Range<usize> {
        self.window_start.min(total)..total
    }

    /// The final pass's segments for [`Self::final_range`]: overlap
    /// removed, committed. Returns the text that replaces the ghost.
    pub fn on_final(&mut self, mut segs: Vec<Segment>) -> String {
        if self.overlap_pending {
            strip_overlap(&self.committed, &mut segs, samples(self.cfg.overlap));
        }
        let out = join(&segs);
        append(&mut self.committed, &out);
        self.ghost.clear();
        self.overlap_pending = false;
        out
    }
}

fn ends_sentence(text: &str) -> bool {
    text.trim_end()
        .trim_end_matches(['"', '\'', ')', '\u{201d}'])
        .ends_with(['.', '?', '!', '\u{2026}'])
}

/// Lowercase alphanumerics only, for comparing words and passes.
fn normalize(text: &str) -> String {
    text.split_whitespace()
        .map(normalize_word)
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn normalize_word(w: &str) -> String {
    w.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn join(segments: &[Segment]) -> String {
    let mut out = String::new();
    for s in segments {
        append(&mut out, &s.text);
    }
    out
}

fn append(out: &mut String, text: &str) {
    let t = text.trim();
    if t.is_empty() {
        return;
    }
    if !out.is_empty() {
        out.push(' ');
    }
    out.push_str(t);
}

/// The most words of committed text an overlap is compared with.
const TAIL_WORDS: usize = 6;

/// Removes from the start of `segments` the words that repeat the end of
/// `committed` because the window re-heard the last `overlap` samples of
/// committed audio. Only words that (by their place in their segment) fall
/// into that overlap are candidates, so a sentence the speaker really says
/// twice survives. The first of them may be a garbled rest of a word cut
/// in half ("…of voice input" re-heard as "the voice input"): it is skipped
/// when at least two words after it match. Compared without case and
/// punctuation; segments left empty are dropped.
pub fn strip_overlap(committed: &str, segments: &mut Vec<Segment>, overlap: usize) {
    let tail: Vec<String> = {
        let all: Vec<&str> = committed.split_whitespace().collect();
        all[all.len().saturating_sub(TAIL_WORDS)..]
            .iter()
            .map(|w| normalize_word(w))
            .collect()
    };
    // Words that start within the overlap (plus a little slack), with
    // their time estimated by position within the segment.
    let slack = samples(Duration::from_millis(300));
    let mut head: Vec<String> = Vec::new();
    'segs: for seg in segments.iter() {
        let ws: Vec<&str> = seg.text.split_whitespace().collect();
        let span = seg.end.saturating_sub(seg.start);
        for (i, w) in ws.iter().enumerate() {
            let at = seg.start + span * i / ws.len().max(1);
            if at > overlap + slack || head.len() > TAIL_WORDS {
                break 'segs;
            }
            head.push(normalize_word(w));
        }
    }
    let matches = |skip: usize, k: usize| {
        skip + k <= head.len()
            && k <= tail.len()
            && head[skip..skip + k] == tail[tail.len() - k..]
            && head[skip..skip + k].iter().all(|w| !w.is_empty())
    };
    let best = (0..=1usize)
        .flat_map(|skip| (1..=TAIL_WORDS).map(move |k| (skip, k)))
        .filter(|&(skip, k)| (skip == 0 || k >= 2) && matches(skip, k))
        .max_by_key(|&(skip, k)| (skip + k, std::cmp::Reverse(skip)));
    let Some((skip, k)) = best else { return };
    let mut drop = skip + k;
    segments.retain_mut(|s| {
        if drop == 0 {
            return true;
        }
        let words: Vec<&str> = s.text.split_whitespace().collect();
        let n = drop.min(words.len());
        drop -= n;
        s.text = words[n..].join(" ");
        !s.text.is_empty()
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: usize = SAMPLE_RATE as usize;

    fn seg(text: &str, start_s: f32, end_s: f32) -> Segment {
        Segment {
            text: text.into(),
            start: (start_s * S as f32) as usize,
            end: (end_s * S as f32) as usize,
        }
    }

    #[test]
    fn scheduling_never_overlaps_and_waits_for_new_audio() {
        let mut d = LiveDictation::new(LiveConfig::default());
        assert_eq!(d.next_pass(S / 4, false), None, "too little audio");
        let r = d.next_pass(S, false).unwrap();
        assert_eq!(r, 0..S);
        d.started(&r);
        assert_eq!(d.next_pass(2 * S, true), None, "a pass is running");
        assert_eq!(d.next_pass(S + S / 4, false), None, "not enough new audio");
        assert_eq!(d.next_pass(2 * S, false), Some(0..2 * S));
    }

    #[test]
    fn partials_grow_as_ghost_text() {
        let mut d = LiveDictation::new(LiveConfig::default());
        let u = d.on_partial(0..S, vec![seg("Hello", 0.0, 0.8)]);
        assert_eq!(
            u,
            Update {
                commit: "".into(),
                ghost: "Hello".into()
            }
        );
        let u = d.on_partial(0..2 * S, vec![seg("Hello, this is", 0.0, 1.9)]);
        assert_eq!(u.ghost, "Hello, this is");
        assert_eq!(d.committed(), "");
    }

    #[test]
    fn a_stable_finished_sentence_is_committed() {
        let mut d = LiveDictation::new(LiveConfig::default());
        let first = vec![seg("Fix the bug.", 0.0, 2.5), seg("Then", 3.0, 3.4)];
        // Seen once: not yet stable.
        let u = d.on_partial(0..4 * S, first.clone());
        assert_eq!(u.commit, "");
        assert_eq!(u.ghost, "Fix the bug. Then");
        // Seen again, and 1.5 s of audio followed it: committed.
        let u = d.on_partial(
            0..5 * S,
            vec![seg("Fix the bug.", 0.0, 2.5), seg("Then run it", 3.0, 4.6)],
        );
        assert_eq!(u.commit, "Fix the bug.");
        assert_eq!(u.ghost, "Then run it");
        assert_eq!(d.committed(), "Fix the bug.");
        // The next window starts a second before the cut.
        assert_eq!(d.next_pass(6 * S, false), Some((S * 3 / 2)..6 * S));
    }

    #[test]
    fn an_unfinished_or_changing_sentence_waits() {
        let mut d = LiveDictation::new(LiveConfig::default());
        d.on_partial(0..4 * S, vec![seg("Fix the bag.", 0.0, 2.5)]);
        // Changed between passes.
        let u = d.on_partial(0..5 * S, vec![seg("Fix the bug.", 0.0, 2.5)]);
        assert_eq!(u.commit, "");
        // No sentence end.
        let mut d = LiveDictation::new(LiveConfig::default());
        d.on_partial(0..4 * S, vec![seg("Fix the bug and", 0.0, 2.5)]);
        let u = d.on_partial(0..5 * S, vec![seg("Fix the bug and", 0.0, 2.5)]);
        assert_eq!(u.commit, "");
        // Still being spoken (ends at the window's end).
        let mut d = LiveDictation::new(LiveConfig::default());
        d.on_partial(0..3 * S, vec![seg("Fix it.", 0.0, 2.9)]);
        let u = d.on_partial(0..3 * S, vec![seg("Fix it.", 0.0, 2.9)]);
        assert_eq!(u.commit, "");
    }

    #[test]
    fn a_long_window_is_committed_all_but_the_last_segment() {
        let mut d = LiveDictation::new(LiveConfig::default());
        let u = d.on_partial(
            0..21 * S,
            vec![seg("one two three", 0.0, 9.0), seg("four five", 9.0, 20.9)],
        );
        assert_eq!(u.commit, "one two three");
        assert_eq!(u.ghost, "four five");
        assert_eq!(d.final_range(22 * S), 8 * S..22 * S);
    }

    #[test]
    fn a_long_single_segment_is_cut_at_the_end_with_overlap_deduped() {
        let mut d = LiveDictation::new(LiveConfig::default());
        let u = d.on_partial(0..21 * S, vec![seg("we talked for a long time", 0.0, 21.0)]);
        assert_eq!(u.commit, "we talked for a long time");
        assert_eq!(u.ghost, "");
        let r = d.next_pass(23 * S, false).unwrap();
        assert_eq!(r.start, 20 * S);
        // The re-heard second repeats "long time".
        let u = d.on_partial(r, vec![seg("long time and then more", 0.0, 2.9)]);
        assert_eq!(u.ghost, "and then more");
        assert_eq!(
            d.on_final(vec![seg("Long time, and then more.", 0.0, 2.5)]),
            "and then more."
        );
        assert_eq!(d.committed(), "we talked for a long time and then more.");
    }

    #[test]
    fn stale_passes_are_ignored() {
        let mut d = LiveDictation::new(LiveConfig::default());
        d.on_partial(0..21 * S, vec![seg("a b", 0.0, 21.0)]);
        let u = d.on_partial(0..22 * S, vec![seg("a b c", 0.0, 22.0)]);
        assert_eq!(u.commit, "");
        assert_eq!(d.committed(), "a b");
    }

    #[test]
    fn overlap_dedupe() {
        let strip = |committed: &str, segs: &mut Vec<Segment>| strip_overlap(committed, segs, S);
        let mut segs = vec![seg("Time, and the", 0.0, 1.0), seg("rest.", 1.0, 2.0)];
        strip("it took a long time", &mut segs);
        assert_eq!(join(&segs), "and the rest.");
        // Whole first segment repeated: dropped.
        let mut segs = vec![seg("long time.", 0.0, 0.8), seg("Next", 1.0, 2.0)];
        strip("a long time", &mut segs);
        assert_eq!(join(&segs), "Next");
        // A garbled first word ("of" heard as "the").
        let mut segs = vec![seg("the voice input. Hello there", 0.0, 3.0)];
        strip("a test of voice input.", &mut segs);
        assert_eq!(join(&segs), "Hello there");
        // Nothing in common: untouched.
        let mut segs = vec![seg("Hello there", 0.0, 1.0)];
        strip("a long time", &mut segs);
        assert_eq!(join(&segs), "Hello there");
        let mut segs = vec![seg("x", 0.0, 1.0)];
        strip("", &mut segs);
        assert_eq!(join(&segs), "x");
        // A sentence said again later (outside the overlap) survives.
        let mut segs = vec![seg("Hello, this is a test.", 0.8, 3.5)];
        strip("Hello, this is a test.", &mut segs);
        assert_eq!(join(&segs), "Hello, this is a test.");
        let mut segs = vec![seg("Hello this is a test of voice input.", 0.0, 3.5)];
        strip(
            "of voice input. Hello, this is a test of voice input.",
            &mut segs,
        );
        assert_eq!(join(&segs), "Hello this is a test of voice input.");
        assert!(ends_sentence("Done.\"") && ends_sentence("Really?") && !ends_sentence("and"));
        assert_eq!(normalize("Hello, World!"), "hello world");
    }

    #[test]
    fn final_without_partials_is_the_whole_text() {
        let mut d = LiveDictation::new(LiveConfig::default());
        assert_eq!(d.final_range(3 * S), 0..3 * S);
        assert_eq!(d.on_final(vec![seg(" Hello. ", 0.0, 1.0)]), "Hello.");
        assert_eq!(d.ghost(), "");
    }
}
