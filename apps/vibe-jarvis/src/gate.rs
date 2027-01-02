//! The safety tiers of Jarvis's tools, enforced here in the app (not only
//! in Claude's prompt):
//!
//! - [`Tier::ReadOnly`]: runs at once;
//! - [`Tier::Everyday`] (start or stop a session, answer a plain prompt,
//!   open the GUI): runs at once (a plain "yeah" to "shall I?" is enough);
//! - [`Tier::Risky`] (end a session, discard a branch, merge, or a prompt
//!   or answer that deletes files or force-pushes): the tool doesn't run.
//!   It returns a read-back and a confirmation id; `confirm(id)` runs it,
//!   and only once the user's next words after the read-back are "do it"
//!   ([`is_do_it`]). "Yeah", or Claude calling `confirm` on its own in
//!   the same turn, is refused.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::actions::words;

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

/// How long a read-back waits for "do it".
pub const CONFIRM_TTL: Duration = Duration::from_secs(5 * 60);

/// Why `text` (a prompt, an answer, a command to allow) is risky: it
/// deletes files, force-pushes or throws work away. `None` when it looks
/// harmless.
pub fn risky_text(text: &str) -> Option<&'static str> {
    let t = text.to_lowercase();
    let squashed: String = t.split_whitespace().collect::<Vec<_>>().join(" ");
    let has = |needles: &[&str]| needles.iter().any(|n| squashed.contains(n));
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
        return Some("it deletes files");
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
        return Some("it throws work away");
    }
    let w = words(&t);
    let any = |list: &[&str]| w.iter().any(|x| list.contains(&x.as_str()));
    if any(&[
        "delete", "deletes", "deleting", "wipe", "wiping", "erase", "erasing", "purge", "nuke",
    ]) {
        return Some("it deletes files");
    }
    None
}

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

/// A risky call waiting for "do it".
#[derive(Debug, Clone)]
pub struct Pending {
    pub id: String,
    pub tool: String,
    pub args: Value,
    pub readback: String,
    /// [`Gate::heard`]'s count when it was held.
    heard_at: u64,
    /// [`Gate::heard`]'s count when the turn that held it ended (its
    /// read-back was out); `None`: that turn still runs. "Do it" counts
    /// only after it: words added while the turn ran never confirm.
    shown_at: Option<u64>,
    at: Instant,
    /// Its place in the order of holds.
    serial: u64,
}

#[derive(Default)]
struct State {
    /// How many times the user spoke (or typed), and the last words.
    heard: u64,
    last: String,
    next_id: u64,
    pending: BTreeMap<String, Pending>,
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
        s.last = text.to_string();
    }

    /// The user's last words were an answer to something else (a Fable
    /// offer, an override phrase): they confirm no read-back.
    pub fn spend(&self) {
        self.lock().last.clear();
    }

    /// Hold `tool(args)` until confirmed; its confirmation id.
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
    /// read-back say "do it"; else why not (it stays held unless it's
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
                "Refused: the user hasn't answered the read-back yet. Read it back (\"{}\") and \
                 wait for them to say \"do it\". Nothing was done.",
                p.readback
            ));
        }
        // "Do it" answers the last read-back, not an older one.
        if let Some(newer) = s.pending.values().find(|q| q.serial > p.serial) {
            return Err(format!(
                "Refused: {} was read back after {id}, so \"do it\" was about that one. Nothing \
                 was done; read {id} back again if the user wants it too.",
                newer.id
            ));
        }
        if !is_do_it(&s.last) {
            return Err(format!(
                "Refused: the user said {:?}, not \"do it\", so nothing was done. It needs the \
                 words \"do it\"; ask again if they want it.",
                s.last
            ));
        }
        // Older read-backs are dropped: they were never confirmed.
        s.pending.retain(|_, q| q.serial > p.serial);
        Ok(p)
    }

    /// A brain turn ended: what it held has been read back, and only the
    /// user's words from now on can confirm it.
    pub fn turn_over(&self) {
        let mut s = self.lock();
        let heard = s.heard;
        for p in s.pending.values_mut() {
            p.shown_at.get_or_insert(heard);
        }
    }

    /// When the newest read-back still waiting was made (the app weighs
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

    /// Drop every read-back waiting for "do it" (the user dismissed him);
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

    /// The calls waiting for "do it".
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
    fn do_it_and_not() {
        for yes in ["do it", "Do it!", "yes, do it.", "ok just do it now"] {
            assert!(is_do_it(yes), "{yes}");
        }
        for no in [
            "yeah",
            "yes",
            "don't do it",
            "do not do it",
            "wait, do it later",
            "doing it",
            "",
        ] {
            assert!(!is_do_it(no), "{no}");
        }
    }

    #[test]
    fn the_gate_needs_do_it_after_the_read_back() {
        let g = Gate::default();
        g.heard("merge the Dale one");
        let id = g.hold(
            "merge",
            json!({"session": "s1"}),
            "Merge \"Dale\" into master",
        );
        // Claude confirming in the same turn: refused.
        let e = g.confirm(&id).unwrap_err();
        assert!(e.contains("hasn't answered"), "{e}");
        // The turn ends: the read-back is out.
        g.turn_over();
        // "yeah" isn't enough.
        g.heard("yeah");
        let e = g.confirm(&id).unwrap_err();
        assert!(e.contains("not \"do it\""), "{e}");
        // "do it" is.
        g.heard("do it");
        let p = g.confirm(&id).unwrap();
        assert_eq!(
            (p.tool.as_str(), p.args["session"].as_str()),
            ("merge", Some("s1"))
        );
        // Once.
        assert!(g.confirm(&id).unwrap_err().contains("No confirmation"));
        assert!(g.pending().is_empty());

        // Two read-backs: "do it" is about the newer one only.
        let old = g.hold("merge", json!({}), "Merge A");
        let new = g.hold("discard_branch", json!({}), "Discard B");
        g.turn_over();
        g.heard("do it");
        assert!(g.confirm(&old).unwrap_err().contains("was read back after"));
        assert_eq!(g.confirm(&new).unwrap().tool, "discard_branch");
        // The older one went with it: that "do it" was spent.
        assert!(g.confirm(&old).unwrap_err().contains("No confirmation"));
    }

    #[test]
    fn words_spent_on_something_else_confirm_nothing() {
        let g = Gate::default();
        g.heard("end it");
        let id = g.hold("end_session", json!({}), "End \"Dale\"");
        g.turn_over();
        // "do it" answered a newer Fable offer: spent.
        g.heard("do it");
        g.spend();
        let e = g.confirm(&id).unwrap_err();
        assert!(e.contains("not \"do it\""), "{e}");
        assert_eq!(g.pending().len(), 1);
        assert!(g.latest_hold().is_some());
    }

    #[test]
    fn do_it_while_the_turn_that_held_it_still_runs_confirms_nothing() {
        let g = Gate::default();
        g.heard("merge the Dale one");
        let id = g.hold("merge", json!({}), "Merge \"Dale\"");
        // Words added while that turn still runs: the read-back isn't out.
        g.heard("do it");
        let e = g.confirm(&id).unwrap_err();
        assert!(e.contains("hasn't answered"), "{e}");
        // The turn ends with those words the last heard: still not an
        // answer to the read-back.
        g.turn_over();
        let e = g.confirm(&id).unwrap_err();
        assert!(e.contains("hasn't answered"), "{e}");
        // "Do it" after it: yes.
        g.heard("do it");
        assert_eq!(g.confirm(&id).unwrap().tool, "merge");
    }
}
