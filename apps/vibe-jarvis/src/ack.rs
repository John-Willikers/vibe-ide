//! Instant acknowledgements: the moment a line of the user's is taken
//! (typed or spoken, after the voice and "talking to me?" checks), he
//! says a short pre-built phrase ("Lemme look.", "On it.") picked by a
//! cheap local rule from what kind of line it is ([`kind_of`]), while the
//! brain works out the real answer. The phrases' audio is made at start
//! (and when the voice changes) so they play with no TTS delay
//! ([`crate::ui::Speaker::prepare`]).
//!
//! No ack for lines that answer something ("do it", "yeah", "no"), for
//! dismissals, for lines too short or unclear to classify, and while the
//! brain's answers come quicker than an ack would help ([`QUICK`]).

use std::time::Duration;

use crate::actions::words;

/// What kind of line it is, for the ack.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// A question about how things are ("how's the server?").
    Status,
    /// Something to do ("start", "stop", "merge", "work on…").
    Action,
    /// Let's think something out ("let's plan out…").
    Planning,
    /// More words while he's still on the last request.
    Adding,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Status => "status",
            Kind::Action => "action",
            Kind::Planning => "planning",
            Kind::Adding => "adding",
        }
    }

    /// Its phrases (the ones with "boss" are picked rarely).
    pub fn phrases(self) -> &'static [&'static str] {
        match self {
            Kind::Status => &[
                "Lemme look.",
                "One sec.",
                "Let me check.",
                "Checking.",
                "Lemme see, boss.",
            ],
            Kind::Action => &[
                "On it.",
                "You got it.",
                "Alright.",
                "Sure thing.",
                "On it, boss.",
            ],
            Kind::Planning => &[
                "Alright, let's think it through.",
                "Okay, let's work it out.",
                "Let's see here.",
                "Alright, let's chew on it, boss.",
            ],
            Kind::Adding => &[
                "Got it, adding that.",
                "Gotcha, I'll fold that in.",
                "Noted, adding it.",
                "Got it, boss, adding that.",
            ],
        }
    }
}

/// Every phrase (what is made ahead of time).
pub fn all_phrases() -> Vec<String> {
    [Kind::Status, Kind::Action, Kind::Planning, Kind::Adding]
        .iter()
        .flat_map(|k| k.phrases().iter().map(|p| p.to_string()))
        .collect()
}

/// Answers coming quicker than this (the brain's first sound, measured)
/// get no ack: the real answer is nearly there.
pub const QUICK: Duration = Duration::from_millis(700);

/// Words that answer something rather than ask for something.
const REPLIES: &[&str] = &[
    "yes",
    "yeah",
    "yep",
    "yup",
    "ya",
    "sure",
    "ok",
    "okay",
    "no",
    "nope",
    "nah",
    "nevermind",
    "cancel",
    "thanks",
    "thank",
    "cool",
    "great",
    "right",
    "correct",
    "alright",
    "fine",
    "good",
    "perfect",
    "please",
    "go",
    "ahead",
    "do",
    "it",
    "that",
    "one",
    "first",
    "second",
    "third",
    "the",
    "both",
    "neither",
    "either",
    "allow",
    "deny",
    "exactly",
    "uh",
    "huh",
    "hmm",
    "mm",
    "boss",
    "jarvis",
    "thats",
    "all",
    "later",
    "enough",
    "for",
    "now",
    "we",
    "re",
    "were",
];

const ACTIONS: &[&str] = &[
    "start", "stop", "merge", "end", "kill", "open", "run", "launch", "discard", "answer",
    "restart", "publish", "approve", "tell", "send", "spin", "kick", "fire", "resume", "close",
    "cancel", "reject", "accept", "pick", "switch", "escalate", "make", "create", "fix", "retry",
];

const QUESTIONS: &[&str] = &[
    "what", "whats", "how", "hows", "is", "are", "any", "anything", "did", "does", "do", "has",
    "have", "where", "who", "when", "why", "which", "can", "could", "status", "check", "show",
    "list", "give", "whos", "wheres", "was", "were", "will",
];

/// What kind of line `text` is; `None`: no ack (an answer to something,
/// a dismissal, too short or unclear).
pub fn kind_of(text: &str) -> Option<Kind> {
    if crate::gate::is_do_it(text) {
        return None;
    }
    let w = words(text);
    if w.is_empty() {
        return None;
    }
    // "Yeah", "no, the second one", "sure, go ahead": an answer.
    if w.iter().all(|x| REPLIES.contains(&x.as_str())) {
        return None;
    }
    if w.len() < 2 {
        return None;
    }
    let has = |list: &[&str]| w.iter().any(|x| list.contains(&x.as_str()));
    let lower = text.to_lowercase();
    if has(&["plan", "planning", "brainstorm", "design"])
        || lower.contains("think it through")
        || lower.contains("think through")
        || lower.contains("figure out")
        || lower.contains("work out")
    {
        return Some(Kind::Planning);
    }
    let first = w[0].as_str();
    let first_two = w.get(1).map(String::as_str);
    if ACTIONS.contains(&first)
        || (first == "lets" && first_two.is_some_and(|x| ACTIONS.contains(&x)))
        || lower.contains("work on")
        || (first == "go" && has(&["merge", "start", "stop"]))
    {
        return Some(Kind::Action);
    }
    if text.trim_end().ends_with('?') || QUESTIONS.contains(&first) {
        return Some(Kind::Status);
    }
    if has(ACTIONS) {
        return Some(Kind::Action);
    }
    None
}

/// Picks the phrase: no phrase twice in a row, "boss" rarely, and no ack
/// at all while the brain answers quick.
#[derive(Debug, Default)]
pub struct Acks {
    /// The last phrase said.
    last: Option<&'static str>,
    /// Acks said since the last one with "boss".
    since_boss: u32,
    /// How many were picked (the cheap spread of picks).
    n: u64,
    seed: u64,
    /// The brain's recent first-sound time, smoothed (ms).
    answer_ms: Option<f64>,
}

/// At least this many acks between two with "boss".
const BOSS_EVERY: u32 = 5;

impl Acks {
    pub fn new() -> Self {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(7);
        Self {
            seed: seed | 1,
            since_boss: BOSS_EVERY,
            ..Self::default()
        }
    }

    /// The brain's answer sounded `took` after the user's line.
    pub fn answer_took(&mut self, took: Duration) {
        let ms = took.as_secs_f64() * 1000.0;
        self.answer_ms = Some(match self.answer_ms {
            Some(m) => m * 0.6 + ms * 0.4,
            None => ms,
        });
    }

    /// The real answer usually sounds within [`QUICK`]: no ack.
    pub fn answers_quick(&self) -> bool {
        self.answer_ms.is_some_and(|m| m < QUICK.as_millis() as f64)
    }

    /// The phrase for a line of `kind` (`None`: skip it, answers come
    /// quick). [`Kind::Adding`] is always said: it tells the user the words
    /// went in.
    pub fn pick(&mut self, kind: Kind) -> Option<&'static str> {
        if kind != Kind::Adding && self.answers_quick() {
            return None;
        }
        let phrases = kind.phrases();
        let candidates: Vec<&'static str> = phrases
            .iter()
            .copied()
            .filter(|p| Some(*p) != self.last)
            .filter(|p| !p.contains("boss") || self.since_boss >= BOSS_EVERY)
            .collect();
        let candidates = if candidates.is_empty() {
            phrases.to_vec()
        } else {
            candidates
        };
        self.n += 1;
        // xorshift: cheap, spread enough for a handful of phrases.
        let mut x = self
            .seed
            .wrapping_add(self.n.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let p = candidates[(x % candidates.len() as u64) as usize];
        if p.contains("boss") {
            self.since_boss = 0;
        } else {
            self.since_boss += 1;
        }
        self.last = Some(p);
        Some(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_sorted_by_kind() {
        for (line, kind) in [
            ("how's the server doing?", Some(Kind::Status)),
            ("what's running on the PC", Some(Kind::Status)),
            ("any sessions waiting on me", Some(Kind::Status)),
            ("start a session on vibe-ide", Some(Kind::Action)),
            ("merge the Dale one", Some(Kind::Action)),
            ("work on the open issues on vibe-ide", Some(Kind::Action)),
            ("let's plan out the tray icon", Some(Kind::Planning)),
            ("help me think it through", Some(Kind::Planning)),
            ("do it", None),
            ("yes, do it", None),
            ("yeah", None),
            ("no, the second one", None),
            ("sure, go ahead", None),
            ("okay", None),
            ("hmm", None),
            ("the blue whale sings", None),
            ("", None),
        ] {
            assert_eq!(kind_of(line), kind, "{line}");
        }
    }

    #[test]
    fn no_phrase_twice_in_a_row_and_boss_rarely() {
        let mut a = Acks::new();
        let mut last = None;
        let mut boss = 0;
        for _ in 0..200 {
            let p = a.pick(Kind::Action).unwrap();
            assert_ne!(Some(p), last);
            last = Some(p);
            boss += usize::from(p.contains("boss"));
        }
        assert!(boss <= 200 / BOSS_EVERY as usize + 1, "{boss}");
        // All four kinds have phrases, and they're all made ahead.
        assert_eq!(all_phrases().len(), 18);
    }

    #[test]
    fn quick_answers_get_no_ack_but_adding_always_does() {
        let mut a = Acks::new();
        a.answer_took(Duration::from_millis(300));
        assert!(a.answers_quick());
        assert_eq!(a.pick(Kind::Status), None);
        assert!(a.pick(Kind::Adding).is_some());
        for _ in 0..5 {
            a.answer_took(Duration::from_millis(2500));
        }
        assert!(!a.answers_quick());
        assert!(a.pick(Kind::Status).is_some());
    }
}
