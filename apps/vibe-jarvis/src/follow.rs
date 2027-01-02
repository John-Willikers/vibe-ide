//! The GUI follows Jarvis: when a write tool starts something the user
//! can look at (a session, a Plan thread, an Epic coordinator session,
//! published drafts), the Vibe IDE windows watching the pipe are asked to
//! show it ([`vibe_client::jarvis::Event::Follow`]). They do it without
//! coming forward (the user may be mid-game), per their "Follow Jarvis"
//! setting, and answer with [`vibe_client::jarvis::Request::Followed`]:
//! switched, noticed (the user was busy in it: a notice with Show) or
//! skipped. No GUI watching: nothing is started (only `open_gui` starts
//! one).
//!
//! A tool offers what it started ([`offer`]) the moment it exists (a Plan
//! thread shows before the planner answers); [`actions::run_with`]
//! (crate::actions::run_with) runs each write tool inside [`scope`], then
//! [`settle`]s: waits briefly for the answers, writes the debug-log line,
//! and gives the note the brain's result ends with, so Jarvis says "It's up
//! on your screen." only when a GUI did switch.

use std::cell::RefCell;
use std::future::Future;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use vibe_client::jarvis::{DebugKind, FollowOutcome, OpenProject};

use crate::hub::Hub;

/// How long a follow waits for the GUIs' answers (they answer in
/// milliseconds; only an older GUI, which never does, costs the wait).
pub const FOLLOW_WAIT: Duration = Duration::from_secs(3);

/// One GUI's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FollowAck {
    pub outcome: FollowOutcome,
    pub gui: String,
    pub why: String,
}

/// A follow sent (or not: no GUI watching), waiting to be settled.
pub struct Pending {
    pub what: String,
    /// `None`: no GUI was watching, nothing was sent.
    sent: Option<Sent>,
}

struct Sent {
    id: u64,
    watchers: usize,
    at: Instant,
    acks: mpsc::UnboundedReceiver<FollowAck>,
}

tokio::task_local! {
    static OFFER: RefCell<Option<Pending>>;
}

/// Run `f` (a write tool) catching what it [`offer`]s.
pub async fn scope<F: Future>(f: F) -> (F::Output, Option<Pending>) {
    OFFER
        .scope(RefCell::new(None), async move {
            let out = f.await;
            let pending = OFFER.with(|o| o.borrow_mut().take());
            (out, pending)
        })
        .await
}

/// `what` was started at `open`: the GUIs watching are asked to show it
/// now. Only the first offer of a call counts (a batch shows its first);
/// outside [`scope`] (a read-only job's call) nothing happens.
pub fn offer(hub: &Hub, what: String, open: OpenProject) {
    let _ = OFFER.try_with(|o| {
        let mut o = o.borrow_mut();
        if o.is_some() {
            return;
        }
        let sent = hub.follow(&what, open).map(|(id, watchers, acks)| Sent {
            id,
            watchers,
            at: Instant::now(),
            acks,
        });
        *o = Some(Pending { what, sent });
    });
}

/// How a follow went, from the GUIs' answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settled {
    /// The best of the answers (switched over noticed over skipped).
    pub outcome: FollowOutcome,
    /// The debug log's line and detail.
    pub line: String,
    pub detail: String,
}

/// Wait (up to [`FOLLOW_WAIT`] from the send) for the GUIs' answers, log
/// the follow, and return the note for the brain (`None`: say nothing
/// about the screen).
pub async fn settle(hub: &Hub, tool: &str, pending: Pending) -> Option<String> {
    let Some(mut sent) = pending.sent else {
        hub.debug(
            DebugKind::Action,
            &format!("follow {tool}: skipped, no Vibe IDE watching"),
            &format!(
                "{}: nothing shown and no GUI started (only open_gui starts one).",
                pending.what
            ),
        );
        return None;
    };
    let mut acks = Vec::new();
    let deadline = sent.at + FOLLOW_WAIT;
    while acks.len() < sent.watchers {
        match tokio::time::timeout_at(deadline.into(), sent.acks.recv()).await {
            Ok(Some(a)) => acks.push(a),
            _ => break,
        }
    }
    hub.forget_follow(sent.id);
    let s = summarize(tool, &pending.what, sent.watchers, &acks);
    hub.debug(DebugKind::Action, &s.line, &s.detail);
    note(s.outcome)
}

/// The log line for a follow `watchers` GUIs were sent, with `acks`.
pub fn summarize(tool: &str, what: &str, watchers: usize, acks: &[FollowAck]) -> Settled {
    let outcome = best(acks);
    let word = match outcome {
        _ if acks.is_empty() => "no answer",
        FollowOutcome::Switched => "switched",
        FollowOutcome::Noticed => "noticed",
        FollowOutcome::Skipped => "skipped",
    };
    let mut detail = vec![what.to_string()];
    for a in acks {
        let gui = if a.gui.trim().is_empty() {
            "a GUI"
        } else {
            a.gui.trim()
        };
        let mut l = format!("{gui}: {}", outcome_word(a.outcome));
        if !a.why.trim().is_empty() {
            l.push_str(&format!(" ({})", a.why.trim()));
        }
        detail.push(l);
    }
    if acks.len() < watchers {
        detail.push(format!(
            "{} GUI(s) didn't answer (an older Vibe IDE doesn't follow).",
            watchers - acks.len()
        ));
    }
    Settled {
        outcome,
        line: format!("follow {tool}: {word}"),
        detail: detail.join("\n"),
    }
}

fn outcome_word(o: FollowOutcome) -> &'static str {
    match o {
        FollowOutcome::Switched => "switched",
        FollowOutcome::Noticed => "noticed",
        FollowOutcome::Skipped => "skipped",
    }
}

fn best(acks: &[FollowAck]) -> FollowOutcome {
    let rank = |o: FollowOutcome| match o {
        FollowOutcome::Switched => 2,
        FollowOutcome::Noticed => 1,
        FollowOutcome::Skipped => 0,
    };
    acks.iter()
        .map(|a| a.outcome)
        .max_by_key(|o| rank(*o))
        .unwrap_or(FollowOutcome::Skipped)
}

/// What the tool's result tells the brain (`None`: nothing).
pub fn note(outcome: FollowOutcome) -> Option<String> {
    match outcome {
        FollowOutcome::Switched => Some(
            "(On screen: Vibe IDE switched to it. You may tell the user \"It's up on your screen.\")"
                .into(),
        ),
        FollowOutcome::Noticed => Some(
            "(Vibe IDE shows a notice for it with a Show button: the user was busy there, so it \
             didn't switch. Don't say it's on their screen.)"
                .into(),
        ),
        FollowOutcome::Skipped => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ack(outcome: FollowOutcome, gui: &str, why: &str) -> FollowAck {
        FollowAck {
            outcome,
            gui: gui.into(),
            why: why.into(),
        }
    }

    #[test]
    fn the_best_answer_wins_and_every_gui_is_logged() {
        let s = summarize(
            "start_session",
            "the session \"Fix it\"",
            3,
            &[
                ack(FollowOutcome::Noticed, "vibe-gui 1", "typed 2 s ago"),
                ack(FollowOutcome::Switched, "vibe-gui 2", ""),
            ],
        );
        assert_eq!(s.outcome, FollowOutcome::Switched);
        assert_eq!(s.line, "follow start_session: switched");
        assert_eq!(
            s.detail,
            "the session \"Fix it\"\nvibe-gui 1: noticed (typed 2 s ago)\nvibe-gui 2: switched\n\
             1 GUI(s) didn't answer (an older Vibe IDE doesn't follow)."
        );
        let s = summarize("start_plan", "x", 1, &[]);
        assert_eq!(s.line, "follow start_plan: no answer");
        assert_eq!(s.outcome, FollowOutcome::Skipped);
        assert!(
            note(FollowOutcome::Switched)
                .unwrap()
                .contains("It's up on your screen.")
        );
        assert!(!note(FollowOutcome::Noticed).unwrap().contains("It's up"));
        assert_eq!(note(FollowOutcome::Skipped), None);
    }

    #[tokio::test]
    async fn offers_outside_a_scope_do_nothing_and_only_the_first_counts() {
        let (hub, _) = crate::hub::tests::hub();
        offer(&hub, "nothing".into(), OpenProject::default());
        let (_, pending) = scope(async {
            offer(&hub, "first".into(), OpenProject::default());
            offer(&hub, "second".into(), OpenProject::default());
        })
        .await;
        let p = pending.unwrap();
        assert_eq!(p.what, "first");
        // Nobody watches: nothing was sent.
        assert!(p.sent.is_none());
    }
}
