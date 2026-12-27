//! Away-only phone push: where the user is, and the phone pushes held
//! while they're at a computer ([`Gate`]).
//!
//! Every GUI reports its computer's input idle time and lock state
//! (`ReportPresence`) every 15 to 30 s and at once when it changes. The
//! user is **present** while some client's latest heartbeat is fresh
//! (under [`STALE`]), not locked, and its idle time (plus the time since
//! the heartbeat) is under the idle threshold; and "I'm away"
//! (`SetAway`) is off. Otherwise **away**: no GUI at all (the phone is
//! all there is), a locked screen, the computer asleep (heartbeats stop),
//! or nobody touching it.
//!
//! With `away_only` (the default), a phone push the rules allow goes out
//! at once while away and is **held** while present. Held pushes:
//!
//! - go out when the user turns away (the TV, the shower): an input
//!   request still waiting, and anything else posted in the last
//!   [`ESCALATE_WINDOW`] still unread;
//! - go out anyway after `unanswered_secs` without any input since they
//!   were posted, for input requests and finished turns (a toast on a
//!   screen nobody is looking at);
//! - are dropped when answered (the session stops waiting) or read in
//!   the bell, and finished turns etc. once older than the window.
//!
//! Quiet hours and mutes still apply when a held push goes out (the hub
//! asks the rules again). Times are passed in, so the state machine is
//! tested without waiting.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use vibe_proto::{Notification, NotifyKind, PhoneSettings, PresenceReport, PresenceState};

/// A heartbeat older than this says nothing: its client went away (closed,
/// asleep, disconnected).
pub(crate) const STALE: Duration = Duration::from_secs(60);

/// Held pushes other than input requests go out on leaving only if
/// posted this recently.
pub(crate) const ESCALATE_WINDOW: Duration = Duration::from_secs(10 * 60);

/// Input within this long after "I'm away" was turned on (the click
/// itself, getting up) doesn't turn it off again.
pub(crate) const MANUAL_GRACE: Duration = Duration::from_secs(15);

/// A client's latest heartbeat.
#[derive(Debug, Clone, Copy)]
struct Beat {
    at: Instant,
    idle: Duration,
    locked: bool,
}

impl Beat {
    /// When the last input on that computer was, by this heartbeat.
    fn last_input(&self) -> Option<Instant> {
        self.at.checked_sub(self.idle)
    }

    fn fresh(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.at) < STALE
    }

    /// Says the user is there, at `now`.
    fn present(&self, now: Instant, idle_limit: Duration) -> bool {
        self.fresh(now)
            && !self.locked
            && self.idle + now.saturating_duration_since(self.at) < idle_limit
    }
}

/// What the gate knows of the phone's policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Policy {
    pub away_only: bool,
    pub idle: Duration,
    pub unanswered: Duration,
}

impl Policy {
    pub fn of(p: &PhoneSettings) -> Self {
        Self {
            away_only: p.away_only,
            idle: Duration::from_secs(u64::from(p.idle_secs.max(10))),
            unanswered: Duration::from_secs(u64::from(p.unanswered_secs.max(10))),
        }
    }
}

/// A push held while the user is at the computer.
#[derive(Debug, Clone)]
struct Held {
    n: Notification,
    posted: Instant,
}

/// The session a notification's link points at.
fn session_of(n: &Notification) -> Option<&str> {
    n.link.as_deref()?.strip_prefix("vibe://session/")
}

/// Presence and the held pushes.
#[derive(Debug, Default)]
pub(crate) struct Gate {
    clients: HashMap<String, Beat>,
    /// "I'm away", since when.
    manual_away: Option<Instant>,
    held: Vec<Held>,
}

impl Gate {
    /// The latest input on any computer, by the heartbeats.
    fn last_input(&self) -> Option<Instant> {
        self.clients.values().filter_map(Beat::last_input).max()
    }

    /// The user is at a computer.
    pub fn present(&self, now: Instant, policy: &Policy) -> bool {
        self.manual_away.is_none() && self.clients.values().any(|b| b.present(now, policy.idle))
    }

    pub fn state(&self, now: Instant, policy: &Policy) -> PresenceState {
        PresenceState {
            away: !self.present(now, policy),
            manual_away: self.manual_away.is_some(),
            held: self.held.len() as u32,
        }
    }

    /// A heartbeat. Input after "I'm away" was turned on (past the
    /// grace) turns it off: the user is back.
    pub fn report(&mut self, r: &PresenceReport, now: Instant) {
        let beat = Beat {
            at: now,
            idle: Duration::from_secs(u64::from(r.idle_secs)),
            locked: r.locked,
        };
        if let (Some(since), Some(input)) = (self.manual_away, beat.last_input())
            && !beat.locked
            && input > since + MANUAL_GRACE
        {
            self.manual_away = None;
        }
        self.clients.insert(r.client.clone(), beat);
        // Forget clients long gone.
        self.clients
            .retain(|_, b| now.saturating_duration_since(b.at) < STALE * 60);
    }

    pub fn set_manual_away(&mut self, away: bool, now: Instant) {
        self.manual_away = away.then_some(now);
    }

    /// A push the rules allow: `true` to send it now, `false` when it is
    /// held.
    pub fn offer(&mut self, n: &Notification, now: Instant, policy: &Policy) -> bool {
        if !policy.away_only || !self.present(now, policy) {
            return true;
        }
        self.held.push(Held {
            n: n.clone(),
            posted: now,
        });
        false
    }

    /// The pushes to send now (the hub asks the rules again first): all
    /// still worth it when the user is away; those nobody reacted to in
    /// time when present. Drops what has gone stale.
    pub fn due(&mut self, now: Instant, policy: &Policy) -> Vec<Notification> {
        let away = !policy.away_only || !self.present(now, policy);
        let last_input = self.last_input();
        let mut out = Vec::new();
        self.held.retain(|h| {
            let age = now.saturating_duration_since(h.posted);
            let input = h.n.kind == NotifyKind::SessionInput;
            if away {
                if input || age < ESCALATE_WINDOW {
                    out.push(h.n.clone());
                }
                return false;
            }
            let unseen = matches!(h.n.kind, NotifyKind::SessionInput | NotifyKind::SessionDone)
                && age >= policy.unanswered
                && last_input.is_none_or(|t| t <= h.posted);
            if unseen {
                out.push(h.n.clone());
                return false;
            }
            // Input requests wait as long as the session does.
            input || age < ESCALATE_WINDOW
        });
        out
    }

    /// Session `sid` isn't waiting for input any more: its held request
    /// is moot.
    pub fn answered(&mut self, sid: &str) {
        self.held
            .retain(|h| !(h.n.kind == NotifyKind::SessionInput && session_of(&h.n) == Some(sid)));
    }

    /// Marked read in the bell (`ids` empty: all).
    pub fn read(&mut self, ids: &[String]) {
        self.held
            .retain(|h| !(ids.is_empty() || ids.contains(&h.n.id)));
    }

    /// How many are held.
    #[cfg(test)]
    pub fn held(&self) -> usize {
        self.held.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(id: &str, kind: NotifyKind, sid: &str) -> Notification {
        Notification {
            id: id.into(),
            at: 0,
            host: "box".into(),
            project_id: Some("app".into()),
            kind,
            title: "t".into(),
            body: "b".into(),
            link: Some(format!("vibe://session/{sid}")),
            priority: kind.default_priority(),
            read: false,
        }
    }

    fn beat(client: &str, idle: u32, locked: bool) -> PresenceReport {
        PresenceReport {
            client: client.into(),
            idle_secs: idle,
            locked,
        }
    }

    const POLICY: Policy = Policy {
        away_only: true,
        idle: Duration::from_secs(120),
        unanswered: Duration::from_secs(60),
    };

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    fn ids(v: &[Notification]) -> Vec<&str> {
        v.iter().map(|n| n.id.as_str()).collect()
    }

    #[test]
    fn present_only_with_a_fresh_active_heartbeat() {
        let t0 = Instant::now();
        let mut g = Gate::default();
        // No GUI at all: away.
        assert!(!g.present(t0, &POLICY));
        g.report(&beat("pc", 5, false), t0);
        assert!(g.present(t0, &POLICY));
        // Idle grows between heartbeats: away once past the threshold.
        g.report(&beat("pc", 65, false), t0 + secs(60));
        assert!(g.present(t0 + secs(100), &POLICY));
        assert!(!g.present(t0 + secs(116), &POLICY));
        // A heartbeat with input again: back.
        g.report(&beat("pc", 1, false), t0 + secs(116));
        assert!(g.present(t0 + secs(116), &POLICY));
        // Locked: away at once, whatever the idle time.
        g.report(&beat("pc", 0, true), t0 + secs(120));
        assert!(!g.present(t0 + secs(120), &POLICY));
        // A stale heartbeat (asleep, closed) says nothing.
        g.report(&beat("pc", 0, false), t0 + secs(130));
        assert!(g.present(t0 + secs(185), &POLICY));
        let quiet = Policy {
            idle: secs(600),
            ..POLICY
        };
        assert!(g.present(t0 + secs(189), &quiet));
        assert!(!g.present(t0 + secs(190), &quiet), "stale after 60s");
        // Any one client present is enough (the PC, while the laptop idles).
        g.report(&beat("laptop", 900, false), t0 + secs(200));
        g.report(&beat("pc", 3, false), t0 + secs(200));
        assert!(g.present(t0 + secs(200), &POLICY));
    }

    #[test]
    fn held_while_present_and_sent_on_leaving() {
        let t0 = Instant::now();
        let mut g = Gate::default();
        // Away: straight out.
        assert!(g.offer(&note("a", NotifyKind::SessionDone, "s1"), t0, &POLICY));
        g.report(&beat("pc", 0, false), t0);
        let input = note("in", NotifyKind::SessionInput, "s1");
        let done = note("done", NotifyKind::SessionDone, "s2");
        let ci = note("ci", NotifyKind::ActionsRunFinished, "x");
        assert!(!g.offer(&input, t0, &POLICY));
        assert!(!g.offer(&done, t0, &POLICY));
        assert!(!g.offer(&ci, t0, &POLICY));
        // Typing away (input after they were posted): kept.
        g.report(&beat("pc", 0, false), t0 + secs(30));
        assert!(g.due(t0 + secs(30), &POLICY).is_empty());
        g.report(&beat("pc", 0, false), t0 + secs(90));
        assert!(g.due(t0 + secs(90), &POLICY).is_empty());
        assert_eq!(g.held(), 3);
        // Leaves (locks the screen): everything still worth it goes.
        g.report(&beat("pc", 0, true), t0 + secs(100));
        assert_eq!(ids(&g.due(t0 + secs(100), &POLICY)), ["in", "done", "ci"]);
        assert_eq!(g.held(), 0);
        // Away now: new ones go straight out.
        assert!(g.offer(&input, t0 + secs(101), &POLICY));
    }

    #[test]
    fn answered_or_read_ones_are_dropped() {
        let t0 = Instant::now();
        let mut g = Gate::default();
        g.report(&beat("pc", 0, false), t0);
        g.offer(&note("in1", NotifyKind::SessionInput, "s1"), t0, &POLICY);
        g.offer(&note("in2", NotifyKind::SessionInput, "s2"), t0, &POLICY);
        g.offer(&note("done", NotifyKind::SessionDone, "s1"), t0, &POLICY);
        g.offer(
            &note("ci", NotifyKind::ActionsRunFinished, "x"),
            t0,
            &POLICY,
        );
        g.answered("s1");
        assert_eq!(g.held(), 3, "only s1's input request goes");
        g.read(&["done".into()]);
        assert_eq!(g.held(), 2);
        // Gone stale while present: the run after the window; the input
        // request waits as long as its session.
        g.report(&beat("pc", 0, false), t0 + secs(700));
        assert!(g.due(t0 + secs(700), &POLICY).is_empty());
        assert_eq!(g.held(), 1);
        // Leaving much later: the prompt still waiting goes.
        g.report(&beat("pc", 0, true), t0 + secs(3600));
        assert_eq!(ids(&g.due(t0 + secs(3600), &POLICY)), ["in2"]);
        // Mark all read empties it.
        g.report(&beat("pc", 0, false), t0 + secs(3601));
        g.offer(
            &note("x", NotifyKind::SessionDone, "s3"),
            t0 + secs(3601),
            &POLICY,
        );
        g.read(&[]);
        assert_eq!(g.held(), 0);
    }

    #[test]
    fn unseen_toasts_go_to_the_phone_after_the_wait() {
        // Watching TV: the GUI is fresh and idle under the threshold when
        // the prompt comes, and nobody touches anything.
        let t0 = Instant::now();
        let mut g = Gate::default();
        g.report(&beat("pc", 20, false), t0);
        let input = note("in", NotifyKind::SessionInput, "s1");
        let ci = note("ci", NotifyKind::ActionsRunFinished, "x");
        assert!(!g.offer(&input, t0, &POLICY));
        assert!(!g.offer(&ci, t0, &POLICY));
        g.report(&beat("pc", 50, false), t0 + secs(30));
        assert!(g.due(t0 + secs(30), &POLICY).is_empty());
        g.report(&beat("pc", 80, false), t0 + secs(60));
        // 60 s without input since it was posted: out, though "present".
        assert!(g.present(t0 + secs(60), &POLICY));
        assert_eq!(ids(&g.due(t0 + secs(60), &POLICY)), ["in"]);
        // An Actions run isn't urgent: it waits for leaving.
        assert_eq!(g.held(), 1);
        // Input after posting keeps a finished turn held past the wait.
        let done = note("done", NotifyKind::SessionDone, "s2");
        g.report(&beat("pc", 0, false), t0 + secs(70));
        g.offer(&done, t0 + secs(70), &POLICY);
        g.report(&beat("pc", 0, false), t0 + secs(100));
        assert!(g.due(t0 + secs(140), &POLICY).is_empty());
        // A longer wait setting is honoured.
        let mut g = Gate::default();
        let patient = Policy {
            unanswered: secs(300),
            idle: secs(600),
            ..POLICY
        };
        g.report(&beat("pc", 0, false), t0);
        g.offer(&input, t0, &patient);
        g.report(&beat("pc", 200, false), t0 + secs(200));
        assert!(g.due(t0 + secs(200), &patient).is_empty());
        g.report(&beat("pc", 300, false), t0 + secs(300));
        assert_eq!(ids(&g.due(t0 + secs(300), &patient)), ["in"]);
    }

    #[test]
    fn manual_away_until_active_again() {
        let t0 = Instant::now();
        let mut g = Gate::default();
        g.report(&beat("pc", 0, false), t0);
        g.set_manual_away(true, t0);
        assert!(!g.present(t0, &POLICY));
        assert!(g.state(t0, &POLICY).manual_away);
        assert!(g.offer(&note("a", NotifyKind::SessionDone, "s"), t0, &POLICY));
        // The click and getting up (within the grace) don't count.
        g.report(&beat("pc", 0, false), t0 + secs(10));
        assert!(!g.present(t0 + secs(10), &POLICY));
        // Idle since: still away.
        g.report(&beat("pc", 50, false), t0 + secs(60));
        assert!(g.state(t0 + secs(60), &POLICY).manual_away);
        // Back at the keyboard: off by itself.
        g.report(&beat("pc", 1, false), t0 + secs(300));
        assert!(!g.state(t0 + secs(300), &POLICY).manual_away);
        assert!(g.present(t0 + secs(300), &POLICY));
        // Or turned off by hand.
        g.set_manual_away(true, t0 + secs(400));
        g.set_manual_away(false, t0 + secs(401));
        g.report(&beat("pc", 90, false), t0 + secs(401));
        assert!(g.present(t0 + secs(401), &POLICY));
    }

    #[test]
    fn away_only_off_sends_everything_at_once() {
        let t0 = Instant::now();
        let mut g = Gate::default();
        g.report(&beat("pc", 0, false), t0);
        let always = Policy {
            away_only: false,
            ..POLICY
        };
        assert!(g.offer(&note("a", NotifyKind::SessionDone, "s"), t0, &always));
        assert_eq!(g.held(), 0);
        // Turned off with some held: they go on the next check.
        g.offer(&note("b", NotifyKind::SessionDone, "s"), t0, &POLICY);
        assert_eq!(ids(&g.due(t0, &always)), ["b"]);
    }
}
