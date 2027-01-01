//! Finding a piece of work by what it is about: `find_work(query)`
//! searches the gist cards ([`crate::gists`]) by keyword and hands the
//! brain (Sonnet) the candidates with what to do: one clear match →
//! answer about it; two or more close → ask which one ("the Dale dialogue
//! one or the Dale sprite one?"); none → say so and offer
//! `search_transcripts` ([`crate::transcripts`]).
//!
//! Scoring: each word of the query (stop words dropped, plurals and
//! possessives folded: [`crate::gists::words`]) scores its best hit on a
//! card: a keyword, a title word or an issue number 3, a word of the
//! intent or the project 1.5, of the branch 1; a prefix hit (both at
//! least 4 letters) counts 70%. Ended sessions' cards count 60%, so live
//! work wins over old work of the same name.

use std::fmt::Write as _;
use std::sync::Arc;

use serde_json::{Value, json};
use vibe_client::jarvis::GistCard;

use crate::gists::{GistStore, words};
use crate::hosts::HostPool;
use crate::tools::ToolSpec;

pub const FIND_WORK: &str = "find_work";

/// The tools of this module (and of [`crate::transcripts`] and
/// [`crate::agents`]), for the
/// registry.
pub fn specs() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: FIND_WORK,
            description: "Find the sessions and plan threads the user means when they describe work by what \
                      it is about (\"the Dale work\", \"that login bug\") instead of by name: a keyword \
                      search over every piece of work's gist card (what it is for, where it stands, \
                      keywords), live and ended, on every host. Says whether there is one clear match, \
                      several close ones (then ask the user which), or none.",
            schema: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "The user's words for the work, e.g. \"Dale work\"."}
                },
                "required": ["query"],
                "additionalProperties": false
            }),
            read_only: true,
        },
        crate::transcripts::spec(),
    ]
    .into_iter()
    .chain(crate::agents::specs())
    .collect()
}

/// A card and how well it matched.
#[derive(Debug, Clone, PartialEq)]
pub struct Match {
    pub card: GistCard,
    pub score: f64,
    /// The query words it matched.
    pub hits: Vec<String>,
}

/// What the matches say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Nothing matched.
    None,
    /// One clear match: the first.
    One,
    /// This many close matches (the first ones): ask which.
    Close(usize),
}

impl Verdict {
    pub fn text(self) -> String {
        match self {
            Verdict::None => "no match".into(),
            Verdict::One => "one clear match".into(),
            Verdict::Close(n) => format!("{n} close matches: ask which"),
        }
    }
}

/// A second match this close to the first (or closer) makes it a question.
pub const CLOSE: f64 = 0.67;
/// Most close matches offered.
pub const MAX_CLOSE: usize = 4;
/// Most matches listed.
pub const MAX_LISTED: usize = 6;

const W_STRONG: f64 = 3.0;
const W_MID: f64 = 1.5;
const W_WEAK: f64 = 1.0;
const PREFIX: f64 = 0.7;
const ENDED: f64 = 0.6;

fn hit(word: &str, candidates: &[String]) -> f64 {
    let mut best: f64 = 0.0;
    for c in candidates {
        if c == word {
            return 1.0;
        }
        let (short, long) = if c.len() < word.len() {
            (c.as_str(), word)
        } else {
            (word, c.as_str())
        };
        if short.len() >= 4 && long.starts_with(short) {
            best = best.max(PREFIX);
        }
    }
    best
}

/// `card`'s score for the query `words` (0 when none matched), and the
/// words it matched.
pub fn score(card: &GistCard, query: &[String]) -> (f64, Vec<String>) {
    let mut strong: Vec<String> = card.keywords.iter().flat_map(|k| words(k)).collect();
    strong.extend(words(&card.title));
    strong.extend(card.issues.iter().map(|n| n.to_string()));
    let mut mid = words(&card.intent);
    mid.extend(words(&card.project_id));
    let weak = words(&card.branch);
    let mut total = 0.0;
    let mut hits = Vec::new();
    for w in query {
        let s = (hit(w, &strong) * W_STRONG)
            .max(hit(w, &mid) * W_MID)
            .max(hit(w, &weak) * W_WEAK);
        if s > 0.0 {
            total += s;
            hits.push(w.clone());
        }
    }
    if card.ended {
        total *= ENDED;
    }
    (total, hits)
}

/// The cards matching `query`, best first (live before ended, newer
/// first on a tie).
pub fn search(cards: &[GistCard], query: &str) -> Vec<Match> {
    let q = words(query);
    let mut out: Vec<Match> = cards
        .iter()
        .filter_map(|c| {
            let (score, hits) = score(c, &q);
            (score > 0.0).then(|| Match {
                card: c.clone(),
                score,
                hits,
            })
        })
        .collect();
    out.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then(a.card.ended.cmp(&b.card.ended))
            .then(b.card.updated_ms.cmp(&a.card.updated_ms))
    });
    out
}

/// One, several close, or none.
pub fn verdict(matches: &[Match]) -> Verdict {
    let Some(top) = matches.first() else {
        return Verdict::None;
    };
    let close = matches
        .iter()
        .take(MAX_CLOSE)
        .filter(|m| m.score >= top.score * CLOSE)
        .count();
    if close <= 1 {
        Verdict::One
    } else {
        Verdict::Close(close)
    }
}

/// One card in a line for the brain, with what it is doing now.
pub fn card_line(pool: &HostPool, m: &Match) -> String {
    let c = &m.card;
    let mut state = if c.ended {
        "ended".to_string()
    } else {
        "not listed right now".to_string()
    };
    let mut host = c.host_label.clone();
    if let Some(slot) = pool.hosts().into_iter().find(|s| s.spec.key == c.host) {
        host = slot.label();
        let s = slot.lock();
        if let Some(info) = s.sessions.get(&c.session_id) {
            state = crate::snapshot::status_text(&info.status);
        } else if !c.ended && s.client.is_none() {
            state = "its host isn't connected".into();
        }
    }
    let name = crate::gist_writer::display_name(c);
    let intent = c.intent.trim().replace('\n', " / ");
    format!(
        "{} \"{name}\" on {host}, project {} (id {}; {state}): {intent} [matched: {}]",
        c.kind.noun(),
        c.project_id,
        crate::context::short_id(&c.session_id),
        m.hits.join(", ")
    )
}

/// The debug-log entry for a `find_work`: which cards matched (with their
/// scores and matched words) and the verdict.
pub fn log_lines(query: &str, matches: &[Match], v: Verdict) -> (String, String) {
    let line = format!(
        "find_work {query:?}: {} card(s) matched, {}",
        matches.len(),
        v.text()
    );
    let detail = matches
        .iter()
        .take(MAX_LISTED)
        .map(|m| {
            format!(
                "{:.1} {} \"{}\" on {} ({}{}) [{}]",
                m.score,
                m.card.kind.noun(),
                crate::gist_writer::display_name(&m.card),
                m.card.host,
                crate::context::short_id(&m.card.session_id),
                if m.card.ended { ", ended" } else { "" },
                m.hits.join(", ")
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    (line, detail)
}

/// The `find_work` answer: the verdict, what to do, the candidates.
pub fn find_work(pool: &HostPool, store: &GistStore, query: &str) -> (String, Vec<Match>, Verdict) {
    let cards = store.all();
    let matches = search(&cards, query);
    let v = verdict(&matches);
    let mut out = String::new();
    match v {
        Verdict::None => {
            let _ = write!(
                out,
                "No gist card matches {query:?} ({} card(s) searched). Tell the user you can't place \
                 it, and offer to search the full conversations (search_transcripts).",
                cards.len()
            );
            return (out, matches, v);
        }
        Verdict::One => {
            let _ = writeln!(
                out,
                "1 clear match for {query:?}. Answer about it (session_status, read_last_answer, \
                 list_agents take its id):"
            );
        }
        Verdict::Close(n) => {
            let _ = writeln!(
                out,
                "{n} close matches for {query:?}. Ask the user which one they mean, naming each by what \
                 it is about (e.g. \"the Dale dialogue one or the Dale sprite one?\"), unless the \
                 conversation already makes it clear:"
            );
        }
    }
    for (i, m) in matches.iter().take(MAX_LISTED).enumerate() {
        let _ = writeln!(out, "{}. {}", i + 1, card_line(pool, m));
    }
    if matches.len() > MAX_LISTED {
        let _ = writeln!(out, "(and {} weaker matches)", matches.len() - MAX_LISTED);
    }
    (out, matches, v)
}

/// What a tool of [`specs`] found: its text, and for `find_work` the
/// matches and the verdict (for the debug log).
pub type Found = (String, Option<(Vec<Match>, Verdict)>);

/// Run one of the tools of [`specs`] (`None`: not one of them).
pub async fn call(
    pool: &Arc<HostPool>,
    store: &GistStore,
    name: &str,
    args: &Value,
) -> Option<Result<Found, String>> {
    match name {
        FIND_WORK => Some(
            match args
                .get("query")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|q| !q.is_empty())
            {
                Some(q) => {
                    let (text, matches, v) = find_work(pool, store, q);
                    Ok((text, Some((matches, v))))
                }
                None => Err("query is required: the user's words for the work.".into()),
            },
        ),
        crate::transcripts::SEARCH_TRANSCRIPTS => Some(
            crate::transcripts::call(pool, store, args)
                .await
                .map(|t| (t, None)),
        ),
        _ => crate::agents::call(pool, store, name, args)
            .await
            .map(|r| r.map(|t| (t, None))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gists::tests::card;
    use vibe_client::jarvis::WorkKind;

    fn cards() -> Vec<GistCard> {
        let mut dialogue = card("devbox", "s1", "Dale tavern dialogue");
        dialogue.keywords = vec!["dale".into(), "dialogue".into(), "tavern".into()];
        let mut sprite = card("devbox", "s2", "");
        sprite.intent = "Draw Dale's walking sprite sheet.\nHalf done.".into();
        sprite.keywords = vec!["dale".into(), "sprite".into(), "animation".into()];
        let mut ci = card("local", "s3", "Fix the CI cache");
        ci.keywords = vec!["ci".into(), "cache".into(), "github actions".into()];
        ci.issues = vec![209];
        let mut plan = card("devbox", "p1", "Inventory redesign");
        plan.kind = WorkKind::PlanThread;
        plan.keywords = vec!["inventory".into(), "items".into()];
        vec![dialogue, sprite, ci, plan]
    }

    fn ids(m: &[Match]) -> Vec<&str> {
        m.iter().map(|m| m.card.session_id.as_str()).collect()
    }

    #[test]
    fn two_dale_sessions_are_close_one_word_more_is_clear() {
        let all = cards();
        let m = search(&all, "how we doing on the Dale work?");
        assert_eq!(ids(&m), ["s1", "s2"]);
        assert_eq!(verdict(&m), Verdict::Close(2));
        let m = search(&all, "the Dale sprites");
        assert_eq!(ids(&m)[0], "s2");
        assert_eq!(verdict(&m), Verdict::One);
        assert_eq!(m[0].hits, ["dale", "sprite"]);
    }

    #[test]
    fn one_none_issues_plan_threads_and_ended_cards() {
        let all = cards();
        assert_eq!(verdict(&search(&all, "the CI stuff")), Verdict::One);
        assert_eq!(ids(&search(&all, "issue #209")), ["s3"]);
        assert_eq!(verdict(&search(&all, "the weather app")), Verdict::None);
        let m = search(&all, "inventory plan");
        assert_eq!(ids(&m), ["p1"]);
        // Prefix hits count ("anim" in "animation").
        assert_eq!(ids(&search(&all, "anim")), ["s2"]);
        // An ended Dale session doesn't tie with a live one.
        let mut with_old = all.clone();
        with_old[0].ended = true;
        let m = search(&with_old, "dale");
        assert_eq!(ids(&m), ["s2", "s1"]);
        assert_eq!(verdict(&m), Verdict::One);
    }
}
