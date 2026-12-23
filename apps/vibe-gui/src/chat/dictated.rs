//! Where the last cloud dictation sits in the composer, for its Clean up
//! button: a byte range that follows the user's edits (typing before it
//! moves it, typing inside it grows or shrinks it), so Clean up tidies the
//! region's current text.
//!
//! The textarea reports edits after the update that made them, so the edit
//! that put the dictation in is still on its way when the range is set:
//! until an edit leaves the text as it was then (`base`), edits are the
//! dictation's own and are skipped.

use std::ops::Range;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dictated {
    range: Range<usize>,
    /// The composer text when the range was set, until the edits caught up
    /// with it.
    base: Option<String>,
}

impl Dictated {
    /// The dictation is `range` of `value` (the composer's text now), with
    /// surrounding whitespace left out. `None` when that is empty.
    pub fn new(value: &str, range: Range<usize>) -> Option<Self> {
        let range = trim_range(value, range)?;
        Some(Self {
            range,
            base: Some(value.to_string()),
        })
    }

    /// An edit of the composer: bytes `start..old_end` became
    /// `start..new_end`, leaving `after`. False once the dictation is gone
    /// (deleted, or the text was replaced wholesale).
    pub fn on_edit(
        &mut self,
        start: usize,
        old_end: usize,
        new_end: usize,
        after: impl FnOnce() -> String,
    ) -> bool {
        if let Some(base) = &self.base {
            // An edit from before the range was set.
            if after() == *base {
                self.base = None;
            }
            return true;
        }
        match shift(self.range.clone(), start, old_end, new_end) {
            Some(r) => {
                self.range = r;
                true
            }
            None => false,
        }
    }

    /// The region in `value` (the composer's text now), if it still fits.
    pub fn range_in(&self, value: &str) -> Option<Range<usize>> {
        if let Some(base) = &self.base
            && base != value
        {
            // Edits we haven't heard of yet: the range can't be trusted.
            return None;
        }
        let r = self.range.clone();
        (r.end <= value.len() && value.is_char_boundary(r.start) && value.is_char_boundary(r.end))
            .then_some(r)
            .and_then(|r| trim_range(value, r))
    }
}

/// `range` of `text` without leading and trailing whitespace; `None` if
/// nothing is left (or the range doesn't fit).
pub fn trim_range(text: &str, range: Range<usize>) -> Option<Range<usize>> {
    let s = text.get(range.clone())?;
    let lead = s.len() - s.trim_start().len();
    let trail = s.len() - s.trim_end().len();
    let r = range.start + lead..range.end - trail;
    (r.start < r.end).then_some(r)
}

/// `range` after the edit `start..old_end` → `start..new_end`; `None` when
/// the edit removed it.
pub fn shift(
    range: Range<usize>,
    start: usize,
    old_end: usize,
    new_end: usize,
) -> Option<Range<usize>> {
    let grow = |n: usize| (n + new_end).checked_sub(old_end);
    let r = if old_end <= range.start {
        // Before it (an insertion right at its start too): it moves.
        grow(range.start)?..grow(range.end)?
    } else if start >= range.end {
        // After it (typing right at its end too): unchanged.
        range
    } else if start >= range.start && old_end <= range.end {
        // Inside it: it grows or shrinks.
        range.start..grow(range.end)?
    } else {
        // Across an edge: it covers the edit too.
        range.start.min(start)..grow(range.end.max(old_end))?
    };
    (r.start < r.end).then_some(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Applies an edit to `text` and `d` the way the textarea reports it.
    fn edit(text: &mut String, d: &mut Dictated, at: Range<usize>, new: &str) -> bool {
        text.replace_range(at.clone(), new);
        let t = text.clone();
        d.on_edit(at.start, at.end, at.start + new.len(), move || t)
    }

    fn region<'a>(text: &'a str, d: &Dictated) -> &'a str {
        &text[d.range_in(text).expect("region")]
    }

    #[test]
    fn the_dictations_own_edit_is_skipped() {
        let mut text = String::from("Note: ");
        // The dictation went in; the range is set before its edit arrives.
        let before = text.clone();
        text.push_str("hey Claude ");
        let mut d = Dictated::new(&text, 6..text.len()).unwrap();
        assert_eq!(region(&text, &d), "hey Claude");
        // Its edit arrives: skipped (the region doesn't move).
        let t = text.clone();
        assert!(d.on_edit(before.len(), before.len(), text.len(), move || t));
        assert_eq!(region(&text, &d), "hey Claude");
        // Typing before it moves it.
        assert!(edit(&mut text, &mut d, 0..0, ">> "));
        assert_eq!(text, ">> Note: hey Claude ");
        assert_eq!(region(&text, &d), "hey Claude");
        // Typing after it leaves it.
        let end = text.len();
        assert!(edit(&mut text, &mut d, end..end, "thanks"));
        assert_eq!(region(&text, &d), "hey Claude");
    }

    #[test]
    fn edits_inside_change_the_region() {
        let mut text = String::from("hey cloud fix it");
        let mut d = Dictated::new(&text, 0..text.len()).unwrap();
        d.base = None;
        // "cloud" -> "Claude"
        assert!(edit(&mut text, &mut d, 4..9, "Claude"));
        assert_eq!(region(&text, &d), "hey Claude fix it");
        // A deletion inside shrinks it.
        assert!(edit(&mut text, &mut d, 10..14, ""));
        assert_eq!(region(&text, &d), "hey Claude it");
        // Typing at its very end is outside it.
        let end = text.len();
        assert!(edit(&mut text, &mut d, end..end, "!"));
        assert_eq!(region(&text, &d), "hey Claude it");
    }

    #[test]
    fn edits_across_an_edge_and_removal() {
        let mut text = String::from("A: hey Claude. B");
        let mut d = Dictated::new(&text, 3..14).unwrap();
        d.base = None;
        assert_eq!(region(&text, &d), "hey Claude.");
        // Replacing "A: hey" covers the edit too.
        assert!(edit(&mut text, &mut d, 0..6, "Hi"));
        assert_eq!(text, "Hi Claude. B");
        assert_eq!(region(&text, &d), "Hi Claude.");
        // Deleting it all ends it.
        let r = d.range_in(&text).unwrap();
        assert!(!edit(&mut text, &mut d, r, ""));
    }

    #[test]
    fn unknown_edits_make_the_region_unusable() {
        let text = "hello there";
        let d = Dictated::new(text, 0..5).unwrap();
        assert_eq!(d.range_in(text), Some(0..5));
        assert_eq!(d.range_in("something else"), None);
    }

    #[test]
    fn trimming() {
        assert_eq!(trim_range("  hi  ", 0..6), Some(2..4));
        assert_eq!(trim_range("   ", 0..3), None);
        assert_eq!(trim_range("abc", 1..9), None);
        assert!(Dictated::new(" ", 0..1).is_none());
        // Multi-byte text keeps char boundaries.
        let t = "café ok";
        assert_eq!(&t[trim_range(t, 0..t.len()).unwrap()], "café ok");
    }

    #[test]
    fn shift_cases() {
        assert_eq!(shift(5..10, 0, 0, 3), Some(8..13));
        assert_eq!(shift(5..10, 0, 2, 0), Some(3..8));
        assert_eq!(shift(5..10, 10, 10, 4 + 10), Some(5..10));
        assert_eq!(shift(5..10, 6, 8, 6), Some(5..8));
        assert_eq!(shift(5..10, 3, 7, 3), Some(3..6));
        assert_eq!(shift(5..10, 5, 10, 5), None);
        assert_eq!(shift(5..10, 0, 20, 0), None);
    }
}
