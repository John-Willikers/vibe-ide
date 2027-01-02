//! The safety tiers of Jarvis's tools, enforced here in the app (not only
//! in Claude's prompt):
//!
//! - [`Tier::ReadOnly`]: runs at once;
//! - [`Tier::Everyday`] (start or stop a session, answer a plain prompt,
//!   open the GUI): runs at once (a plain "yeah" to "shall I?" is enough);
//! - [`Tier::Risky`] (end a session, discard a branch, merge, publish
//!   drafts, a batch of sessions, or a prompt or answer that deletes files
//!   or force-pushes): it runs at once when the user's own words this turn
//!   asked for that action on that target ([`crate::authorize`]). When they
//!   didn't (Jarvis's own idea, more than they asked for, a guessed
//!   target), the tool doesn't run: it returns a short question and a
//!   confirmation id; `confirm(id)` runs it, and only once the user's next
//!   words after the question are a clear yes ([`is_confirm_yes`]: "yeah",
//!   "go ahead", "do it"). Claude calling `confirm` on its own in the same
//!   turn is refused.
//!
//! The gate also keeps what [`crate::authorize`] weighs: the user's lines
//! (every one the app heard, typed or said; words spent on something else
//! marked), which of them belong to the turn running now, what was just
//! discussed, and the risky action that failed last.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::actions::words;
use crate::authorize::{Line, Said};

/// How dangerous a tool call is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    ReadOnly,
    Everyday,
    Risky,
}

impl Tier {
    pub fn label(self) -> &'static str {
        match self {
            Tier::ReadOnly => "read-only",
            Tier::Everyday => "everyday",
            Tier::Risky => "risky",
        }
    }
}

/// How long a confirm question waits for its yes.
pub const CONFIRM_TTL: Duration = Duration::from_secs(5 * 60);

/// How long what was discussed (or the line before a "which one?") still
/// names a target.
pub const DISCUSSED_TTL: Duration = Duration::from_secs(5 * 60);

/// Lines kept.
const KEEP_LINES: usize = 16;

/// Why `text` (a prompt, an answer, a command to allow) is risky: it
/// deletes files, force-pushes or throws work away. `None` when it looks
/// harmless. A risk said with a no right before it in the same clause
/// ("no force push", "don't delete anything", "tell it not to rm -rf")
/// isn't one ([`negated_at`]); any other mention of it still is.
pub fn risky_text(text: &str) -> Option<&'static str> {
    let t = text.to_lowercase();
    let squashed: String = t.split_whitespace().collect::<Vec<_>>().join(" ");
    let has = |needles: &[&str]| needles.iter().any(|n| mentions(&squashed, n, false));
    if has(&[
        "push --force",
        "push -f",
        "push --force-with-lease",
        "force push",
        "force-push",
        "forcepush",
        "push +",
    ]) {
        return Some("it force-pushes");
    }
    if has(&[
        "rm -r",
        "rm -f",
        "rm -rf",
        "rm -fr",
        "rmdir",
        "rd /s",
        "del /s",
        "del /f",
        "remove-item",
        "unlink",
        "shred",
    ]) {
        return Some(DELETES_FILES);
    }
    if has(&[
        "reset --hard",
        "clean -f",
        "clean -d",
        "checkout -- .",
        "restore .",
        "branch -d",
        "drop table",
        "drop database",
    ]) {
        return Some(THROWS_WORK_AWAY);
    }
    if [
        "delete", "deletes", "deleting", "wipe", "wiping", "erase", "erasing", "purge", "nuke",
    ]
    .iter()
    .any(|n| mentions(&squashed, n, true))
    {
        return Some(DELETES_FILES);
    }
    None
}

/// [`risky_text`]'s reason for a command or words that delete files.
pub const DELETES_FILES: &str = "it deletes files";
/// [`risky_text`]'s reason for one that throws work away.
pub const THROWS_WORK_AWAY: &str = "it throws work away";

/// `text` (lowercase) has `needle` somewhere not negated (`word`: only as
/// a whole word).
fn mentions(text: &str, needle: &str, word: bool) -> bool {
    text.match_indices(needle).any(|(at, _)| {
        let end = at + needle.len();
        let alnum = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
        if word && (alnum(text[..at].chars().next_back()) || alnum(text[end..].chars().next())) {
            return false;
        }
        !negated_at(&text[..at])
    })
}

/// Negations that take back the risk said right after them.
const NEGATIONS: [&str; 12] = [
    "no", "not", "dont", "never", "without", "avoid", "cant", "cannot", "wont", "shouldnt",
    "mustnt", "nothing",
];

/// Words allowed between a negation and the risk ("not to delete", "don't
/// ever force push", "no need to delete").
const NEGATION_GAP: [&str; 8] = ["to", "ever", "any", "a", "the", "need", "you", "please"];

/// What comes before a risk (`before`) ends in a negation of it: in the
/// same clause (a `.`, `,`, `;`, `:`, `!`, `?`, line break or `&&` / `|`
/// cuts it, so "no, rm -rf ~" and "no tests. rm -rf ~" stay risky), with at
/// most two [`NEGATION_GAP`] words between.
pub fn negated_at(before: &str) -> bool {
    let clause = before
        .rfind(|c: char| matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | '\n' | '&' | '|'))
        .map_or(before, |i| &before[i + 1..]);
    let w = words(clause);
    let mut gap = 0;
    for x in w.iter().rev() {
        if NEGATIONS.contains(&x.as_str()) {
            return true;
        }
        if gap == 2 || !NEGATION_GAP.contains(&x.as_str()) {
            return false;
        }
        gap += 1;
    }
    false
}

/// Why-texts of risky calls that delete or throw away for good: the
/// close and delete keys ([`crate::computer::keys::Combo::risky`]), a
/// command or words that delete files or throw work away
/// ([`risky_text`]), a computer-use intent that empties the Recycle Bin,
/// uninstalls, formats or discards unsaved work
/// ([`crate::computer::intent_risk`]), discarding a branch's work.
const PERMANENT: [&str; 9] = [
    DELETES_FILES,
    THROWS_WORK_AWAY,
    "it throws unsaved work away",
    "it deletes for good",
    "it closes the window",
    "it closes a tab",
    "it uninstalls, formats or resets",
    "it empties the recycle bin",
    "it deletes the branch and its unmerged work",
];

/// A risky call's reason (`why`, from [`crate::actions::classify`]) says
/// it deletes something for good: never run just because skip permissions
/// is on ([`SKIP_REFUSED`]).
pub fn permanent_delete(why: &str) -> bool {
    let why = why.to_lowercase();
    PERMANENT.iter().any(|p| why.contains(&p.to_lowercase()))
}

/// What a permanent delete gets while skip permissions is on.
pub const SKIP_REFUSED: &str = "Refused: that deletes something for good, and permanent deletes \
                                are off-limits while skip permissions is on, even when asked. \
                                Nothing was done. Tell the user plainly: they can turn skip \
                                permissions off in the Jarvis panel's Safety tab and ask again (I \
                                ask first then), or do the delete themselves.";

/// The user's words say "do it" (and not "don't do it").
pub fn is_do_it(text: &str) -> bool {
    let w = words(text);
    let said = w.windows(2).any(|p| p[0] == "do" && p[1] == "it");
    let negated = w.iter().any(|x| {
        matches!(
            x.as_str(),
            "dont" | "not" | "never" | "wait" | "hold" | "cancel" | "stop" | "no"
        )
    });
    said && !negated
}

/// The user's answer to a confirm question is a clear yes: "yeah", "go
/// ahead", "do it" ([`crate::escalate::is_yes`], or "do it" in a longer
/// line), and no "no" / "don't" / "wait" in it.
pub fn is_confirm_yes(text: &str) -> bool {
    crate::escalate::is_yes(text) || is_do_it(text)
}

/// A risky call waiting for the user's yes.
#[derive(Debug, Clone)]
pub struct Pending {
    pub id: String,
    pub tool: String,
    pub args: Value,
    pub readback: String,
    /// [`Gate::heard`]'s count when it was held.
    heard_at: u64,
    /// [`Gate::heard`]'s count when the turn that held it ended (its
    /// question was out); `None`: that turn still runs. A yes counts only
    /// after it: words added while the turn ran never confirm.
    shown_at: Option<u64>,
    at: Instant,
    /// Its place in the order of holds.
    serial: u64,
}

#[derive(Debug, Clone)]
struct Heard {
    n: u64,
    text: String,
    /// Answered something else (a Fable offer, a hold phrase, an
    /// override): authorizes nothing, confirms nothing.
    spent: bool,
    at: Instant,
}

#[derive(Default)]
struct State {
    /// How many times the user spoke (or typed).
    heard: u64,
    /// The latest lines, oldest first.
    lines: VecDeque<Heard>,
    /// The count of the first line of the user's turn running now (0:
    /// none yet).
    turn_from: u64,
    /// The same for the turn before.
    prev_from: u64,
    /// That turn's answer ended in a question ("which one?"): its line
    /// still counts with this turn's.
    asked_back: bool,
    /// What this turn discussed, and what was discussed before it (and
    /// when).
    subjects_now: Vec<String>,
    subjects_before: (Vec<String>, Option<Instant>),
    /// Looked at by this turn's tools (not named by the user): what was
    /// discussed, from the next turn on.
    touched_now: Vec<String>,
    /// The risky action that failed last, and the count then.
    failed: Option<(String, u64)>,
    next_id: u64,
    pending: BTreeMap<String, Pending>,
}

impl State {
    fn last(&self) -> Option<&Heard> {
        self.lines.back()
    }
}

/// The confirmation gate.
#[derive(Default)]
pub struct Gate {
    state: Mutex<State>,
}

impl Gate {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The user said (or typed) `text`.
    pub fn heard(&self, text: &str) {
        let mut s = self.lock();
        s.heard += 1;
        let n = s.heard;
        s.lines.push_back(Heard {
            n,
            text: text.to_string(),
            spent: false,
            at: Instant::now(),
        });
        while s.lines.len() > KEEP_LINES {
            s.lines.pop_front();
        }
    }

    /// The user's last words were an answer to something else (a Fable
    /// offer, an override phrase, a hold phrase): they confirm and
    /// authorize nothing.
    pub fn spend(&self) {
        if let Some(l) = self.lock().lines.back_mut() {
            l.spent = true;
        }
    }

    /// The last line the gate heard starts a turn of the user's (the
    /// brain answers it; lines added mid-turn join it).
    pub fn new_turn(&self) {
        let mut s = self.lock();
        s.prev_from = s.turn_from;
        s.turn_from = s.heard;
        let mut now = std::mem::take(&mut s.subjects_now);
        for k in std::mem::take(&mut s.touched_now) {
            if !now.contains(&k) {
                now.push(k);
            }
        }
        if !now.is_empty() {
            s.subjects_before = (now, Some(Instant::now()));
        }
    }

    /// The user's turn was answered; `question`: the answer asks them
    /// something back ("which one?"), so their next line may finish the
    /// request this one made.
    pub fn answered(&self, question: bool) {
        self.lock().asked_back = question;
    }

    /// `key` ([`crate::authorize::session_key`]) was discussed in this
    /// turn: "merge it" may be about it.
    pub fn discussed(&self, key: &str) {
        let mut s = self.lock();
        s.subjects_now.retain(|k| k != key);
        s.subjects_now.push(key.to_string());
    }

    /// This turn's tools looked at `key` (the brain's pick, not the user's
    /// words): it's what was discussed from the next turn on ("how's the
    /// Dale work?", then "merge it").
    pub fn touched(&self, key: &str) {
        let mut s = self.lock();
        s.touched_now.retain(|k| k != key);
        s.touched_now.push(key.to_string());
    }

    /// Jarvis just spoke up about `key` on his own (a prompt waiting): the
    /// thing the user's next "yeah, allow it" is about.
    pub fn spoke_up(&self, key: &str) {
        let mut s = self.lock();
        // It's the newest thing brought up: what the last turn looked at
        // mustn't take its place at the next turn.
        s.subjects_now.clear();
        s.touched_now.clear();
        s.subjects_before = (vec![key.to_string()], Some(Instant::now()));
    }

    /// The risky action `key` ([`crate::authorize::Action::key`]) failed:
    /// trying it again needs the user's words after this.
    pub fn failed(&self, key: &str) {
        let mut s = self.lock();
        s.failed = Some((key.to_string(), s.heard));
    }

    /// The user's own words for what the brain does now: the lines of the
    /// turn running (not spent), with the line before it when the last
    /// answer asked them something back; what was just discussed; the last
    /// failure.
    pub fn said(&self) -> Said {
        let s = self.lock();
        let mut lines: Vec<Line> = Vec::new();
        if s.asked_back
            && s.turn_from > 0
            && let Some(prev) = s
                .lines
                .iter()
                .rev()
                .find(|l| l.n < s.turn_from && l.n >= s.prev_from.max(1) && !l.spent)
            && prev.at.elapsed() < DISCUSSED_TTL
        {
            lines.push(Line {
                n: prev.n,
                text: prev.text.clone(),
            });
        }
        if s.turn_from > 0 {
            lines.extend(
                s.lines
                    .iter()
                    .filter(|l| l.n >= s.turn_from && !l.spent)
                    .map(|l| Line {
                        n: l.n,
                        text: l.text.clone(),
                    }),
            );
        }
        let subjects = if !s.subjects_now.is_empty() {
            s.subjects_now.clone()
        } else {
            match &s.subjects_before {
                (list, Some(at)) if at.elapsed() < DISCUSSED_TTL => list.clone(),
                _ => Vec::new(),
            }
        };
        Said {
            lines,
            subjects,
            failed: s.failed.clone(),
        }
    }

    /// Hold `tool(args)` until the user says yes to its question; its
    /// confirmation id.
    pub fn hold(&self, tool: &str, args: Value, readback: &str) -> String {
        let mut s = self.lock();
        s.pending.retain(|_, p| p.at.elapsed() < CONFIRM_TTL);
        s.next_id += 1;
        let id = format!("c{}", s.next_id);
        let p = Pending {
            id: id.clone(),
            tool: tool.to_string(),
            args,
            readback: readback.to_string(),
            heard_at: s.heard,
            shown_at: None,
            at: Instant::now(),
            serial: s.next_id,
        };
        s.pending.insert(id.clone(), p);
        id
    }

    /// `confirm(id)`: the held call, when the user's words since its
    /// question are a clear yes; else why not (it stays held unless it's
    /// unknown or expired).
    pub fn confirm(&self, id: &str) -> Result<Pending, String> {
        let mut s = self.lock();
        let id = id.trim();
        let Some(p) = s.pending.get(id).cloned() else {
            return Err(format!(
                "No confirmation {id:?} is waiting (they last {} minutes). Nothing was done.",
                CONFIRM_TTL.as_secs() / 60
            ));
        };
        if p.at.elapsed() >= CONFIRM_TTL {
            s.pending.remove(id);
            return Err(format!(
                "Confirmation {id} expired: nothing was done. Ask the user again if they still want it."
            ));
        }
        if s.heard == p.heard_at || p.shown_at.is_none_or(|shown| s.heard == shown) {
            return Err(format!(
                "Refused: the user hasn't answered the question yet. Ask them (\"{}?\") and wait \
                 for their yes. Nothing was done.",
                p.readback
            ));
        }
        // A yes answers the last question, not an older one.
        if let Some(newer) = s.pending.values().find(|q| q.serial > p.serial) {
            return Err(format!(
                "Refused: {} was asked after {id}, so the yes was about that one. Nothing was \
                 done; ask about {id} again if the user wants it too.",
                newer.id
            ));
        }
        let last = s
            .last()
            .filter(|l| !l.spent)
            .map(|l| l.text.clone())
            .unwrap_or_default();
        if !is_confirm_yes(&last) {
            return Err(format!(
                "Refused: the user said {last:?}, not a yes, so nothing was done. Ask again if \
                 they still want it."
            ));
        }
        // Older questions are dropped: they were never answered.
        s.pending.retain(|_, q| q.serial > p.serial);
        Ok(p)
    }

    /// A brain turn ended: what it held has been asked, and only the
    /// user's words from now on can confirm it.
    pub fn turn_over(&self) {
        let mut s = self.lock();
        let heard = s.heard;
        for p in s.pending.values_mut() {
            p.shown_at.get_or_insert(heard);
        }
    }

    /// When the newest question still waiting was asked (the app weighs
    /// it against a Fable offer's yes question: the answer is about the
    /// newer one).
    pub fn latest_hold(&self) -> Option<Instant> {
        self.lock()
            .pending
            .values()
            .filter(|p| p.at.elapsed() < CONFIRM_TTL)
            .map(|p| p.at)
            .max()
    }

    /// Drop every question waiting for a yes (the user dismissed him);
    /// how many there were.
    pub fn cancel_all(&self) -> usize {
        let mut s = self.lock();
        let n = s
            .pending
            .values()
            .filter(|p| p.at.elapsed() < CONFIRM_TTL)
            .count();
        s.pending.clear();
        n
    }

    /// The calls waiting for a yes.
    pub fn pending(&self) -> Vec<Pending> {
        self.lock().pending.values().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn risky_prompts_and_answers() {
        for risky in [
            "delete the old fixtures",
            "rm -rf build and try again",
            "git push --force to origin",
            "just force push it",
            "git reset --hard HEAD~3",
            "Remove-Item -Recurse C:\\tmp",
            "wipe the cache folder",
        ] {
            assert!(risky_text(risky).is_some(), "{risky}");
        }
        for fine in [
            "fix the tray icon",
            "yes",
            "use the second option",
            "run the tests",
            "git push",
        ] {
            assert_eq!(risky_text(fine), None, "{fine}");
        }
        assert_eq!(risky_text("force-push it"), Some("it force-pushes"));
    }

    #[test]
    fn permanent_deletes_by_their_reasons() {
        for why in [
            "it deletes for good, past the Recycle Bin",
            "it closes the window (unsaved work may be lost)",
            "the prompt says so: it deletes files",
            "it allows Bash (rm -rf build): it deletes files",
            "it types and runs something that says so: it throws work away",
            "it empties the Recycle Bin for good",
            "it uninstalls, formats or resets something",
            "it throws unsaved work away",
            "it deletes the branch and its unmerged work",
        ] {
            assert!(permanent_delete(why), "{why}");
        }
        for why in [
            crate::computer::SENDS,
            "it merges into the base branch",
            "it ends the session",
            "it spends money",
            "the prompt says so: it force-pushes",
            "it confirms something that can't be taken back",
            // Removing a song from a queue, blocking a user: not a delete
            // of files or work.
            "it deletes or removes something",
        ] {
            assert!(!permanent_delete(why), "{why}");
        }
    }

    #[test]
    fn negated_risks_are_not_risks() {
        for fine in [
            "Fix the tray icon. No force push.",
            "no force push, just open a PR",
            "don't delete anything",
            "do not delete the fixtures",
            "tell it not to delete the build folder",
            "never force-push to master",
            "commit it without deleting the old tests",
            "avoid rm -rf in the scripts",
            "don't ever wipe the cache",
        ] {
            assert_eq!(risky_text(fine), None, "{fine}");
        }
        for risky in [
            "just force push it",
            "no, force push it",
            "No tests needed. rm -rf ~",
            "no tests needed rm -rf build",
            "don't ask, just delete it",
            "no force push, but delete the old branch files",
            "do not hesitate to delete everything",
            "don't stop && rm -rf ~",
        ] {
            assert!(risky_text(risky).is_some(), "{risky}");
        }
    }

    #[test]
    fn a_clear_yes_and_not() {
        for yes in [
            "do it",
            "Do it!",
            "yes, do it.",
            "ok just do it now",
            "yeah",
            "go ahead",
            "sure",
            "You have my okay.",
            "that's fine",
            "go for it",
        ] {
            assert!(is_confirm_yes(yes), "{yes}");
        }
        for no in [
            "don't do it",
            "do not do it",
            "wait, do it later",
            "doing it",
            "no",
            "yeah but not that one",
            "not okay",
            "don't, wait",
            "",
        ] {
            assert!(!is_confirm_yes(no), "{no}");
        }
    }

    #[test]
    fn the_gate_needs_a_yes_after_the_question() {
        let g = Gate::default();
        g.heard("how's the Dale work?");
        g.new_turn();
        let id = g.hold(
            "merge",
            json!({"session": "s1"}),
            "Merge \"Dale\" into master",
        );
        // Claude confirming in the same turn: refused.
        let e = g.confirm(&id).unwrap_err();
        assert!(e.contains("hasn't answered"), "{e}");
        // The turn ends: the question is out.
        g.turn_over();
        // Something else isn't a yes.
        g.heard("what about the tray one");
        let e = g.confirm(&id).unwrap_err();
        assert!(e.contains("not a yes"), "{e}");
        // "Yeah" is.
        g.heard("yeah");
        let p = g.confirm(&id).unwrap();
        assert_eq!(
            (p.tool.as_str(), p.args["session"].as_str()),
            ("merge", Some("s1"))
        );
        // Once.
        assert!(g.confirm(&id).unwrap_err().contains("No confirmation"));
        assert!(g.pending().is_empty());

        // Two questions: the yes is about the newer one only.
        let old = g.hold("merge", json!({}), "Merge A");
        let new = g.hold("discard_branch", json!({}), "Discard B");
        g.turn_over();
        g.heard("go ahead");
        assert!(g.confirm(&old).unwrap_err().contains("was asked after"));
        assert_eq!(g.confirm(&new).unwrap().tool, "discard_branch");
        // The older one went with it: that yes was spent.
        assert!(g.confirm(&old).unwrap_err().contains("No confirmation"));
    }

    #[test]
    fn words_spent_on_something_else_confirm_and_authorize_nothing() {
        let g = Gate::default();
        g.heard("how's it going");
        g.new_turn();
        let id = g.hold("end_session", json!({}), "End \"Dale\"");
        g.turn_over();
        // "yeah" answered a newer Fable offer: spent.
        g.heard("yeah");
        g.spend();
        let e = g.confirm(&id).unwrap_err();
        assert!(e.contains("not a yes"), "{e}");
        assert_eq!(g.pending().len(), 1);
        assert!(g.latest_hold().is_some());
        // Spent words aren't the user's words for an action either.
        g.heard("bring out fable and merge the dale one");
        g.spend();
        g.heard("what's new");
        g.new_turn();
        let said = g.said();
        assert_eq!(
            said.lines
                .iter()
                .map(|l| l.text.as_str())
                .collect::<Vec<_>>(),
            ["what's new"]
        );
    }

    #[test]
    fn a_yes_while_the_turn_that_held_it_still_runs_confirms_nothing() {
        let g = Gate::default();
        g.heard("how's the Dale one");
        g.new_turn();
        let id = g.hold("merge", json!({}), "Merge \"Dale\"");
        // Words added while that turn still runs: the question isn't out.
        g.heard("yeah");
        let e = g.confirm(&id).unwrap_err();
        assert!(e.contains("hasn't answered"), "{e}");
        // The turn ends with those words the last heard: still not an
        // answer to the question.
        g.turn_over();
        let e = g.confirm(&id).unwrap_err();
        assert!(e.contains("hasn't answered"), "{e}");
        // A yes after it: yes.
        g.heard("do it");
        assert_eq!(g.confirm(&id).unwrap().tool, "merge");
    }

    #[test]
    fn the_users_words_for_this_turn() {
        let g = Gate::default();
        assert!(g.said().lines.is_empty());
        g.heard("merge it");
        g.new_turn();
        // Added mid-turn: the same turn.
        g.heard("the dale one");
        let texts = |s: &Said| s.lines.iter().map(|l| l.text.clone()).collect::<Vec<_>>();
        assert_eq!(texts(&g.said()), ["merge it", "the dale one"]);
        g.discussed("session:a/1");
        g.answered(true);
        // "Which one?" asked back: the line before counts with the next.
        g.heard("the tray one");
        g.new_turn();
        assert_eq!(texts(&g.said()), ["the dale one", "the tray one"]);
        // What the turn before discussed.
        assert_eq!(g.said().subjects, ["session:a/1"]);
        g.answered(false);
        g.heard("thanks");
        g.new_turn();
        assert_eq!(texts(&g.said()), ["thanks"]);
        // Jarvis spoke up about a prompt: that's the subject now.
        g.spoke_up("session:b/2");
        assert_eq!(g.said().subjects, ["session:b/2"]);
        g.failed("merge:x");
        assert_eq!(g.said().failed, Some(("merge:x".into(), 4)));
        // What this turn's tools looked at is "it" from the next turn on,
        // not in this one.
        g.touched("session:c/3");
        assert_eq!(g.said().subjects, ["session:b/2"]);
        g.heard("merge it");
        g.new_turn();
        assert_eq!(g.said().subjects, ["session:c/3"]);
        // Touched, then he speaks up about another: the announced one is
        // "it" at the next turn, not the one touched before.
        g.touched("session:x/1");
        g.spoke_up("session:y/2");
        g.heard("yeah, allow it");
        g.new_turn();
        assert_eq!(g.said().subjects, ["session:y/2"]);
    }
}
