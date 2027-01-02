//! Escalation: hard requests go to a bigger model than the brain's
//! Sonnet, as one-off background jobs ([`crate::jobs`]).
//!
//! - [`RUBRIC`]: how hard a request is, in one place. Sonnet reads it (in
//!   the `escalate` tool's description and the system prompt) and picks a
//!   [`Tier`]; [`score`] is the same rubric as code, for the debug log and
//!   for anything else that has to weigh requests (the dispatcher idea).
//! - [`Tier::Opus`] runs at once; [`Tier::Fable`] starts at once only when
//!   the user's own words asked for Fable ([`crate::authorize`]); else it
//!   is offered and the app starts it after their yes ([`crate::jobs`]).
//! - [`override_of`]: "think hard on this" (Opus) and "bring out Fable"
//!   (Fable, started: they asked) from the user's own words.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The `escalate` tool.
pub const ESCALATE: &str = "escalate";

/// The Opus model jobs run on.
pub const OPUS_MODEL: &str = "claude-opus-5-5";
/// The Fable model: the biggest jobs, only after a yes.
pub const FABLE_MODEL: &str = "claude-fable-5-1";

/// Where a request is answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    /// The brain answers it itself.
    Sonnet,
    /// A background Opus job, started at once.
    Opus,
    /// A background Fable job, offered first.
    Fable,
}

impl Tier {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "sonnet" | "none" | "self" => Some(Self::Sonnet),
            "opus" => Some(Self::Opus),
            "fable" => Some(Self::Fable),
            _ => None,
        }
    }

    /// The model its jobs run on (`None`: the brain answers).
    pub fn model(self) -> Option<&'static str> {
        match self {
            Self::Sonnet => None,
            Self::Opus => Some(OPUS_MODEL),
            Self::Fable => Some(FABLE_MODEL),
        }
    }

    /// Its name as the user hears it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Sonnet => "Sonnet",
            Self::Opus => "Opus",
            Self::Fable => "Fable",
        }
    }
}

/// The rubric (a macro so it can be `concat!`ed into tool descriptions).
macro_rules! rubric {
    () => {
        "How hard is a request? Add a point for each that holds:\n\
         - it asks why, for a root cause, or to debug something, not just what is going on;\n\
         - it asks to design, plan, architect, or compare options and trade-offs;\n\
         - it needs reading a lot: several sessions' answers, every host, whole logs or transcripts;\n\
         - it asks to review, audit or assess work and judge its quality;\n\
         - it is long or has several parts (more than one question);\n\
         - it is about the whole project or codebase (a migration, a rewrite, a deep dive, a full audit): \
           count this one twice.\n\
         0-1 points: answer it yourself (Sonnet). 2-3 points: escalate to Opus (it runs at once). \
         4 or more: it's a Fable-size job, offer Fable (it only runs after the user says yes). \
         Status questions (what's running, is X done, what did Y say) are always 0."
    };
}
pub(crate) use rubric;

/// The rubric Sonnet follows.
pub const RUBRIC: &str = rubric!();

/// Points from which a request goes to Opus.
pub const OPUS_FROM: u32 = 2;
/// Points from which a request is offered to Fable.
pub const FABLE_FROM: u32 = 4;

/// A request's difficulty by [`RUBRIC`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Score {
    pub points: u32,
    pub tier: Tier,
    /// Which rubric lines held.
    pub signals: Vec<&'static str>,
}

impl Score {
    /// One line for the debug log.
    pub fn summary(&self) -> String {
        if self.signals.is_empty() {
            format!("{} point(s) → {}", self.points, self.tier.name())
        } else {
            format!(
                "{} point(s) ({}) → {}",
                self.points,
                self.signals.join(", "),
                self.tier.name()
            )
        }
    }
}

/// The tier for `points`.
pub fn tier_for(points: u32) -> Tier {
    if points >= FABLE_FROM {
        Tier::Fable
    } else if points >= OPUS_FROM {
        Tier::Opus
    } else {
        Tier::Sonnet
    }
}

fn has_any(text: &str, words: &[&str]) -> bool {
    words.iter().any(|w| contains_word(text, w))
}

/// `needle` in `hay` starting and ending at word boundaries (both lower
/// case). A needle ending in `*` matches any word starting with it.
fn contains_word(hay: &str, needle: &str) -> bool {
    find_word(hay, needle).is_some()
}

/// Where [`contains_word`] finds `needle`: its byte range in `hay`.
fn find_word(hay: &str, needle: &str) -> Option<std::ops::Range<usize>> {
    let (needle, prefix) = match needle.strip_suffix('*') {
        Some(n) => (n, true),
        None => (needle, false),
    };
    let bytes = hay.as_bytes();
    let mut from = 0;
    while let Some(i) = hay[from..].find(needle) {
        let start = from + i;
        let end = start + needle.len();
        let before = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let after = prefix || end == hay.len() || !bytes[end].is_ascii_alphanumeric();
        if before && after {
            return Some(start..end);
        }
        from = start + needle.len().max(1);
    }
    None
}

/// The user asked for a tier in so many words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Override {
    pub tier: Tier,
    /// The request with the phrase taken out (empty: "this" is the
    /// question before).
    pub request: String,
    /// The phrase heard.
    pub phrase: &'static str,
}

/// Phrases that send a request to Opus, longest first.
pub const OPUS_PHRASES: [&str; 11] = [
    "think really hard about",
    "think hard on this",
    "think hard about this",
    "think hard about it",
    "think hard on it",
    "think hard about",
    "think hard on",
    "think harder",
    "think hard",
    "put opus on",
    "use opus",
];

/// Phrases that ask for Fable, longest first: in a plain request ("bring
/// out Fable on the audit") the job starts; in a question or with a "don't"
/// ("should we use Fable?", "don't use Fable") it is only offered
/// ([`crate::authorize::plainly_asks`]).
pub const FABLE_PHRASES: [&str; 6] = [
    "bring out the fable",
    "bring out fable",
    "put fable on",
    "get fable on",
    "use fable",
    "fable this",
];

/// "think hard on this" (Opus) or "bring out Fable" (Fable) in `text`:
/// which tier and the rest of the request. The Fable phrases win (the
/// bigger ask); whether Fable then starts is the app's call (see
/// [`FABLE_PHRASES`]).
pub fn override_of(text: &str) -> Option<Override> {
    // ASCII lower case keeps byte offsets, so the rest comes from `text`.
    let lower = text.to_ascii_lowercase();
    let found = FABLE_PHRASES
        .iter()
        .map(|p| (Tier::Fable, *p))
        .chain(OPUS_PHRASES.iter().map(|p| (Tier::Opus, *p)))
        .find_map(|(tier, p)| find_word(&lower, p).map(|r| (tier, p, r)))?;
    let (tier, phrase, range) = found;
    let rest = format!("{} {}", &text[..range.start], &text[range.end..]);
    Some(Override {
        tier,
        request: tidy_rest(&rest),
        phrase,
    })
}

/// What's left around an override phrase, without filler ("on this",
/// "boss", leading "and"/"please", stray punctuation).
fn tidy_rest(rest: &str) -> String {
    const FILLER: [&str; 11] = [
        "on this",
        "about this",
        "on it",
        "about it",
        "for this",
        "for me",
        "please",
        "and",
        "boss",
        "jarvis",
        "hey",
    ];
    let mut s = rest.split_whitespace().collect::<Vec<_>>().join(" ");
    loop {
        let before = s.clone();
        s = s
            .trim_matches(|c: char| c.is_whitespace() || ",.;:!-–—".contains(c))
            .to_string();
        for f in FILLER {
            let lower = s.to_ascii_lowercase();
            if lower.starts_with(f)
                && s[f.len()..]
                    .chars()
                    .next()
                    .is_none_or(|c| !c.is_alphanumeric())
            {
                s = s[f.len()..].to_string();
            }
            let lower = s.to_ascii_lowercase();
            if lower.ends_with(f)
                && s[..s.len() - f.len()]
                    .chars()
                    .last()
                    .is_none_or(|c| !c.is_alphanumeric())
            {
                s.truncate(s.len() - f.len());
            }
        }
        if s == before {
            return s;
        }
    }
}

/// Score `request` by [`RUBRIC`] (a heuristic: Sonnet's own reading is
/// what picks the tier; this is the same rubric for code).
pub fn score(request: &str) -> Score {
    let text = request.trim().to_lowercase();
    let mut points = 0;
    let mut signals = Vec::new();
    let status = has_any(
        &text,
        &[
            "what's running",
            "what is running",
            "is it done",
            "status",
            "how's it going",
            "how is it going",
        ],
    ) && text.len() < 80;
    if status {
        return Score {
            points: 0,
            tier: Tier::Sonnet,
            signals: vec!["status question"],
        };
    }
    let mut hit = |cond: bool, weight: u32, what: &'static str| {
        if cond {
            points += weight;
            signals.push(what);
        }
    };
    hit(
        has_any(
            &text,
            &[
                "why",
                "root cause",
                "debug*",
                "figure out",
                "diagnos*",
                "what went wrong",
            ],
        ),
        1,
        "why / root cause",
    );
    hit(
        has_any(
            &text,
            &[
                "design*",
                "plan",
                "architect*",
                "compare",
                "trade-off*",
                "tradeoff*",
                "pros and cons",
                "strategy",
                "approach",
            ],
        ),
        1,
        "design / compare",
    );
    hit(
        has_any(
            &text,
            &[
                "every session",
                "all sessions",
                "all the sessions",
                "every host",
                "all hosts",
                "all my hosts",
                "transcript*",
                "logs",
                "everything",
            ],
        ),
        1,
        "reads a lot",
    );
    hit(
        has_any(
            &text,
            &["review*", "audit*", "assess*", "evaluat*", "critique"],
        ),
        1,
        "review / judge",
    );
    let questions = text.matches('?').count();
    hit(text.len() > 280 || questions > 1, 1, "long / several parts");
    hit(
        has_any(
            &text,
            &[
                "whole codebase",
                "entire codebase",
                "whole project",
                "entire project",
                "whole repo",
                "migrat*",
                "rewrite",
                "deep dive",
                "full audit",
            ],
        ),
        2,
        "whole project",
    );
    Score {
        points,
        tier: tier_for(points),
        signals,
    }
}

/// What the brain asked for with `escalate`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EscalateArgs {
    /// The request, complete enough for a fresh model to work on.
    pub request: String,
    pub tier: Tier,
    /// Why this tier (for the panel and the debug log).
    pub reason: String,
}

/// Parse `escalate`'s arguments.
pub fn parse_args(args: &Value) -> Result<EscalateArgs, String> {
    let s = |k: &str| {
        args.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string()
    };
    let request = s("request");
    if request.is_empty() {
        return Err("request is required: the user's request, in full.".into());
    }
    let tier_text = s("tier");
    let tier = Tier::parse(&tier_text)
        .ok_or_else(|| format!("tier must be \"opus\" or \"fable\" (got {tier_text:?})."))?;
    if tier == Tier::Sonnet {
        return Err("Answer Sonnet-tier requests yourself; escalate is for opus or fable.".into());
    }
    Ok(EscalateArgs {
        request,
        tier,
        reason: s("reason"),
    })
}

/// `text` in lower case, punctuation to spaces, as words.
fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '\'' || c == '’' {
                c
            } else {
                ' '
            }
        })
        .collect::<String>()
        .replace('’', "'")
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

/// `w` starts with the words of `phrase`.
fn starts_with_words(w: &[String], phrase: &str) -> bool {
    let p: Vec<&str> = phrase.split_whitespace().collect();
    w.len() >= p.len() && w.iter().zip(&p).all(|(a, b)| a == b)
}

/// Most words a yes or a no may have (a longer reply is something else).
pub const MAX_ANSWER_WORDS: usize = 8;

const YES: [&str; 22] = [
    "yes",
    "yeah",
    "yea",
    "yep",
    "yup",
    "sure",
    "ok",
    "okay",
    "aye",
    "absolutely",
    "definitely",
    "please",
    "do it",
    "go ahead",
    "go for it",
    "let's do it",
    "lets do it",
    "let's go",
    "bring it",
    "fire it up",
    "send it",
    "run it",
];

const NO: [&str; 14] = [
    "no",
    "nah",
    "nope",
    "don't",
    "dont",
    "do not",
    "not now",
    "not right now",
    "never mind",
    "nevermind",
    "cancel",
    "skip it",
    "forget it",
    "leave it",
];

/// The user's reply is a yes to a question Jarvis asked ("want it?").
/// Short, no question in it, no "not"/"don't" anywhere.
pub fn is_yes(text: &str) -> bool {
    let w = words(text);
    if w.is_empty() || w.len() > MAX_ANSWER_WORDS || text.contains('?') || is_no(text) {
        return false;
    }
    if w.iter().any(|x| {
        matches!(
            x.as_str(),
            "not" | "don't" | "dont" | "no" | "wait" | "hold" | "never" | "cancel"
        )
    }) {
        return false;
    }
    // "Alright, go for it", "well okay": the yes after a word in front.
    let lead = w
        .iter()
        .position(|x| !YES_LEADS.contains(&x.as_str()))
        .unwrap_or(w.len());
    YES.iter().any(|p| starts_with_words(&w[lead..], p)) || CONSENT.iter().any(|p| has_words(&w, p))
}

/// Said in front of a yes ("alright, go for it", "oh yeah").
const YES_LEADS: [&str; 8] = [
    "alright", "well", "oh", "hey", "jarvis", "boss", "then", "and",
];

/// A yes said anywhere in a short reply: "you have my okay", "that's
/// fine", "sounds good".
const CONSENT: [&str; 22] = [
    "my okay",
    "my ok",
    "my permission",
    "my blessing",
    "my go ahead",
    "my approval",
    "that's fine",
    "thats fine",
    "that's ok",
    "that's okay",
    "that works",
    "fine by me",
    "sounds good",
    "sounds great",
    "please do",
    "go for it",
    "go ahead",
    "do that",
    "do it",
    "green light",
    "all good",
    "you may",
];

/// `w` has the words of `phrase` in a row.
fn has_words(w: &[String], phrase: &str) -> bool {
    let p: Vec<&str> = phrase.split_whitespace().collect();
    w.len() >= p.len()
        && w.windows(p.len())
            .any(|win| win.iter().zip(&p).all(|(a, b)| a == b))
}

/// The user's reply is a no.
pub fn is_no(text: &str) -> bool {
    let w = words(text);
    !w.is_empty() && w.len() <= MAX_ANSWER_WORDS && NO.iter().any(|p| starts_with_words(&w, p))
}

/// The `escalate` tool's description.
pub const DESCRIPTION: &str = concat!(
    "Hand a hard request to a bigger model as a background job, with the same read-only tools. \
     tier \"opus\": the job starts at once; tell the user \"Let me chew on that, boss.\" and stop: \
     the gist comes back to you when it's done. tier \"fable\": for the biggest jobs only; it starts \
     at once when the user asked for Fable by name, else nothing runs yet: the user is asked first \
     and the app starts it only on their yes (the result says which). Give the request \
     in full (the job doesn't see this conversation) and a short reason.\n\n",
    rubric!()
);

/// The `escalate` tool's JSON Schema.
pub fn schema() -> Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "request": {"type": "string", "description": "The user's request in full, with what the job needs to know from this conversation."},
            "tier": {"type": "string", "enum": ["opus", "fable"]},
            "reason": {"type": "string", "description": "Why it's hard (which rubric lines hold), one line."}
        },
        "required": ["request", "tier"],
        "additionalProperties": false
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn status_questions_stay_with_sonnet() {
        for q in ["what's running on the server?", "is it done yet, status?"] {
            let s = score(q);
            assert_eq!(s.tier, Tier::Sonnet, "{q}: {s:?}");
            assert_eq!(s.points, 0);
        }
        assert_eq!(score("hi there").tier, Tier::Sonnet);
    }

    #[test]
    fn hard_requests_go_to_opus_and_the_biggest_to_fable() {
        let s = score(
            "Why does the parser session keep failing? Debug it and compare the two approaches.",
        );
        assert_eq!(s.tier, Tier::Opus, "{s:?}");
        assert!(s.points >= OPUS_FROM);
        let s = score(
            "Do a full audit of the whole codebase and plan the migration to the new protocol",
        );
        assert_eq!(s.tier, Tier::Fable, "{s:?}");
        assert!(s.summary().contains("whole project"), "{}", s.summary());
        // Word boundaries: "display" isn't "plan", "reviewer" is "review*".
        assert!(!contains_word("the display", "plan"));
        assert!(contains_word("ask the reviewers", "review*"));
    }

    #[test]
    fn tiers_by_points() {
        assert_eq!(tier_for(0), Tier::Sonnet);
        assert_eq!(tier_for(1), Tier::Sonnet);
        assert_eq!(tier_for(OPUS_FROM), Tier::Opus);
        assert_eq!(tier_for(FABLE_FROM), Tier::Fable);
        assert_eq!(Tier::Opus.model(), Some(OPUS_MODEL));
        assert_eq!(Tier::Fable.model(), Some(FABLE_MODEL));
    }

    #[test]
    fn yes_and_no() {
        for y in [
            "yes",
            "Yeah, go for it.",
            "yep",
            "sure thing boss",
            "OK do it",
            "go ahead",
            "let’s do it",
            "bring it on",
            "You have my okay.",
            "you have my permission",
            "that's fine",
            "go for it",
            "alright, go for it",
            "sounds good",
            "please do",
            "yep do that",
            "okay go",
        ] {
            assert!(is_yes(y), "{y}");
            assert!(!is_no(y), "{y}");
        }
        for n in [
            "no",
            "Nah.",
            "nope, not now",
            "don't",
            "never mind",
            "not right now",
        ] {
            assert!(is_no(n), "{n}");
            assert!(!is_yes(n), "{n}");
        }
        for other in [
            "",
            "yes but how much will it cost?",
            "sure, wait, no",
            "yes I think the parser session needs a restart and a new prompt too",
            "what's running?",
            "okay not that one",
            "the answer is yes",
            "not okay",
            "don't, wait",
            "that's not fine",
            "you don't have my okay",
            "wait, sounds good but hold on",
            "is that fine?",
        ] {
            assert!(!is_yes(other), "{other}");
        }
    }

    #[test]
    fn override_phrases() {
        let o = override_of("Think hard on this: why is the parser session stuck?").unwrap();
        assert_eq!(o.tier, Tier::Opus);
        assert_eq!(o.request, "why is the parser session stuck?");
        let o = override_of("why is CI red? think hard about it, boss").unwrap();
        assert_eq!((o.tier, o.request.as_str()), (Tier::Opus, "why is CI red?"));
        // Alone: "this" is the question before.
        let o = override_of("Think hard on this.").unwrap();
        assert_eq!((o.tier, o.request.as_str()), (Tier::Opus, ""));
        let o = override_of("Bring out Fable for this: audit every session").unwrap();
        assert_eq!(o.tier, Tier::Fable);
        assert_eq!(o.request, "audit every session");
        let o = override_of("bring out the Fable").unwrap();
        assert_eq!((o.tier, o.request.as_str()), (Tier::Fable, ""));
        // Fable wins when both are said.
        assert_eq!(
            override_of("think hard, no, bring out fable").unwrap().tier,
            Tier::Fable
        );
        for none in [
            "what's running?",
            "I think hardware is the problem",
            "a fable about a fox",
            "rethink hard choices",
        ] {
            assert_eq!(override_of(none), None, "{none}");
        }
    }

    #[test]
    fn arguments() {
        let a =
            parse_args(&json!({"request": " dig in ", "tier": "Opus", "reason": "why"})).unwrap();
        assert_eq!(a.request, "dig in");
        assert_eq!(a.tier, Tier::Opus);
        assert!(parse_args(&json!({"tier": "opus"})).is_err());
        assert!(parse_args(&json!({"request": "x", "tier": "haiku"})).is_err());
        assert!(parse_args(&json!({"request": "x", "tier": "sonnet"})).is_err());
        assert!(DESCRIPTION.contains("0-1 points"));
    }
}
