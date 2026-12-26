//! Follow mode: the center pane tracks the file the agent is writing.
//!
//! One [`Follow`] per session, kept by the workspace only while the app
//! runs: every session starts [`FollowState::Off`] and nothing is
//! persisted. Pure and unit tested; the workspace feeds it the session
//! updates and the clock, and opens what it says.

use std::time::{Duration, Instant};

use vibe_proto::SessionInfo;

/// Whether a session's center pane follows the agent's edits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FollowState {
    /// Never moves on its own (every session starts here).
    #[default]
    Off,
    /// Jumps to each file the agent writes.
    On,
    /// The user looked elsewhere (another tab, a scroll): waits for the
    /// toggle to resume.
    Paused,
}

impl FollowState {
    /// The toggle's next state: Off → On, On → Off, Paused → On (resume).
    pub fn toggled(self) -> Self {
        match self {
            FollowState::Off | FollowState::Paused => FollowState::On,
            FollowState::On => FollowState::Off,
        }
    }

    /// The toggle's tooltip.
    pub fn tooltip(self) -> &'static str {
        match self {
            FollowState::Off => "Follow the agent's edits",
            FollowState::On => "Following the agent's edits (click to stop)",
            FollowState::Paused => "Follow paused: click to resume",
        }
    }

    /// Text next to the toggle's eye, if any.
    pub fn label(self) -> Option<&'static str> {
        match self {
            FollowState::Paused => Some("Paused"),
            FollowState::Off | FollowState::On => None,
        }
    }
}

/// At most one switch per this long: a burst of edits across several files
/// doesn't flicker, and the last one written wins.
pub const FOLLOW_DEBOUNCE: Duration = Duration::from_millis(1500);

/// The first write after a quiet spell waits this long for more, so a
/// quick burst across files makes one switch (to its last file), not two.
pub const FOLLOW_SETTLE: Duration = Duration::from_millis(500);

/// The file the agent wrote last between two views of a session, if any:
/// a path that just started being written (new in `editing`) wins over
/// one whose content stamp moved (a write that finished, or a file that
/// is new to the list). `prev`: `None` the first time the session is
/// seen, which is never a write.
pub fn latest_write(prev: Option<&SessionInfo>, next: &SessionInfo) -> Option<String> {
    let prev = prev?;
    if let Some(p) = next
        .editing
        .iter()
        .rev()
        .find(|p| !prev.editing.contains(p))
    {
        return Some(p.clone());
    }
    next.files
        .iter()
        .rev()
        .find(|f| {
            prev.files
                .iter()
                .find(|o| o.path == f.path)
                .is_none_or(|o| o.stamp != f.stamp)
        })
        .map(|f| f.path.clone())
}

/// What the workspace does with a write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Nothing (Off, Paused, already shown, or queued behind a timer that
    /// is already running).
    Nothing,
    /// Start a timer for this long, then call [`Follow::on_timer`].
    Schedule(Duration),
}

/// One session's follow state.
#[derive(Debug, Clone, Default)]
pub struct Follow {
    state: FollowState,
    /// The file Follow last opened (what the center shows while On).
    current: Option<String>,
    /// The newest write waiting for the timer.
    pending: Option<String>,
    /// A timer is running.
    scheduled: bool,
    /// When Follow last switched files.
    last_open: Option<Instant>,
}

impl Follow {
    pub fn state(&self) -> FollowState {
        self.state
    }

    /// The toggle (button or command): see [`FollowState::toggled`].
    /// Turning on (or resuming) forgets what was shown before, so the next
    /// write opens even when it is the same file.
    pub fn toggle(&mut self) -> FollowState {
        self.state = self.state.toggled();
        self.current = None;
        self.pending = None;
        self.state
    }

    /// The agent wrote `path` at `now`. Writes wait for one timer, which
    /// opens the newest of them: [`FOLLOW_SETTLE`] after a quiet spell,
    /// else whatever is left of [`FOLLOW_DEBOUNCE`] since the last switch.
    pub fn on_write(&mut self, path: String, now: Instant) -> Step {
        if self.state != FollowState::On {
            return Step::Nothing;
        }
        if self.scheduled {
            self.pending = Some(path);
            return Step::Nothing;
        }
        if self.current.as_ref() == Some(&path) {
            // Already shown: the diff refreshes itself.
            return Step::Nothing;
        }
        let wait = match self.last_open.map(|t| now.saturating_duration_since(t)) {
            Some(since) if since < FOLLOW_DEBOUNCE => (FOLLOW_DEBOUNCE - since).max(FOLLOW_SETTLE),
            _ => FOLLOW_SETTLE,
        };
        self.pending = Some(path);
        self.scheduled = true;
        Step::Schedule(wait)
    }

    /// The timer fired: the newest pending write to open, if still wanted
    /// (On, and not the file already shown).
    pub fn on_timer(&mut self, now: Instant) -> Option<String> {
        self.scheduled = false;
        let path = self.pending.take()?;
        if self.state != FollowState::On || self.current.as_ref() == Some(&path) {
            return None;
        }
        self.opened(path.clone(), now);
        Some(path)
    }

    /// The user went to `target` themselves (a tab click, the explorer,
    /// back to the console...; `None`: not a file's diff, e.g. a scroll
    /// or the session panel): On pauses, unless `target` is the file
    /// Follow is showing anyway. True when that paused it.
    pub fn user_moved(&mut self, target: Option<&str>) -> bool {
        if self.state != FollowState::On
            || target.is_some_and(|t| self.current.as_deref() == Some(t))
        {
            return false;
        }
        self.state = FollowState::Paused;
        self.pending = None;
        true
    }

    /// The file Follow last opened, if any.
    pub fn current(&self) -> Option<&str> {
        self.current.as_deref()
    }

    /// The center no longer shows [`Self::current`] (it was closed by
    /// something other than the user): the next write to it opens again.
    pub fn lost_view(&mut self) {
        self.current = None;
    }

    fn opened(&mut self, path: String, now: Instant) {
        self.current = Some(path);
        self.last_open = Some(now);
    }
}

#[cfg(test)]
mod tests {
    use vibe_proto::{ChangedFile, FileStatus};

    use super::*;
    use crate::logic::sessions::tests::session;

    fn file(path: &str, stamp: u64) -> ChangedFile {
        ChangedFile {
            path: path.into(),
            status: FileStatus::Modified,
            additions: 1,
            deletions: 0,
            agents: Vec::new(),
            uncertain: false,
            stamp,
        }
    }

    fn with(files: &[(&str, u64)], editing: &[&str]) -> SessionInfo {
        let mut s = session("s1", "p", 0);
        s.files = files.iter().map(|(p, st)| file(p, *st)).collect();
        s.editing = editing.iter().map(|p| p.to_string()).collect();
        s
    }

    fn on() -> Follow {
        let mut f = Follow::default();
        f.toggle();
        f
    }

    #[test]
    fn latest_write_sees_new_editing_paths_and_stamp_bumps() {
        let a = with(&[("a.rs", 1), ("b.rs", 1)], &[]);
        assert_eq!(latest_write(None, &a), None, "first sight is no write");
        assert_eq!(latest_write(Some(&a), &a), None, "nothing moved");
        let bumped = with(&[("a.rs", 2), ("b.rs", 1)], &[]);
        assert_eq!(latest_write(Some(&a), &bumped).as_deref(), Some("a.rs"));
        let new_file = with(&[("a.rs", 1), ("b.rs", 1), ("c.rs", 5)], &[]);
        assert_eq!(latest_write(Some(&a), &new_file).as_deref(), Some("c.rs"));
        // Starting to write wins over a finished write.
        let started = with(&[("a.rs", 2), ("b.rs", 1)], &["new.rs"]);
        assert_eq!(latest_write(Some(&a), &started).as_deref(), Some("new.rs"));
        // Still writing the same file is no news; its end bumps the stamp.
        let still = with(&[("a.rs", 1), ("b.rs", 1)], &["new.rs"]);
        assert_eq!(latest_write(Some(&still), &still), None);
        // A file dropping out of the list (reverted) isn't a write.
        let fewer = with(&[("a.rs", 1)], &[]);
        assert_eq!(latest_write(Some(&a), &fewer), None);
    }

    #[test]
    fn off_and_paused_never_open() {
        let t = Instant::now();
        let mut f = Follow::default();
        assert_eq!(f.on_write("a.rs".into(), t), Step::Nothing);
        assert_eq!(f.on_timer(t), None);
    }

    /// A write after a quiet spell at `t`: it settles, then opens. Returns
    /// when it opened.
    fn open_quiet(f: &mut Follow, path: &str, t: Instant) -> Instant {
        assert_eq!(f.on_write(path.into(), t), Step::Schedule(FOLLOW_SETTLE));
        let at = t + FOLLOW_SETTLE;
        assert_eq!(f.on_timer(at).as_deref(), Some(path));
        at
    }

    #[test]
    fn writes_settle_then_bursts_land_on_the_last() {
        let t = Instant::now();
        let mut f = on();
        // A quick burst after a quiet spell: one switch, to its last file.
        assert_eq!(f.on_write("x.rs".into(), t), Step::Schedule(FOLLOW_SETTLE));
        assert_eq!(
            f.on_write("y.rs".into(), t + Duration::from_millis(200)),
            Step::Nothing
        );
        assert_eq!(
            f.on_write("a.rs".into(), t + Duration::from_millis(400)),
            Step::Nothing
        );
        let t = t + FOLLOW_SETTLE;
        assert_eq!(f.on_timer(t).as_deref(), Some("a.rs"), "the last wins");
        assert_eq!(f.on_timer(t), None, "fired once");
        // The same file again: already shown.
        assert_eq!(
            f.on_write("a.rs".into(), t + Duration::from_millis(100)),
            Step::Nothing
        );
        // Soon after a switch: one timer, for what's left of the window.
        assert_eq!(
            f.on_write("b.rs".into(), t + Duration::from_millis(500)),
            Step::Schedule(Duration::from_millis(1000))
        );
        assert_eq!(
            f.on_write("c.rs".into(), t + Duration::from_millis(700)),
            Step::Nothing
        );
        assert_eq!(
            f.on_write("d.rs".into(), t + Duration::from_millis(900)),
            Step::Nothing
        );
        let fired = t + FOLLOW_DEBOUNCE;
        assert_eq!(f.on_timer(fired).as_deref(), Some("d.rs"), "the last wins");
        // Never less than the settle time, even at the window's very end.
        assert_eq!(
            f.on_write(
                "e.rs".into(),
                fired + FOLLOW_DEBOUNCE - Duration::from_millis(1)
            ),
            Step::Schedule(FOLLOW_SETTLE)
        );
    }

    #[test]
    fn a_burst_ending_on_the_shown_file_stays_put() {
        let t = Instant::now();
        let mut f = on();
        let t = open_quiet(&mut f, "a.rs", t);
        assert!(matches!(
            f.on_write("b.rs".into(), t + Duration::from_millis(10)),
            Step::Schedule(_)
        ));
        assert_eq!(
            f.on_write("a.rs".into(), t + Duration::from_millis(20)),
            Step::Nothing
        );
        assert_eq!(f.on_timer(t + FOLLOW_DEBOUNCE), None);
    }

    #[test]
    fn looking_elsewhere_pauses_until_resumed() {
        let t = Instant::now();
        let mut f = on();
        let t = open_quiet(&mut f, "a.rs", t);
        // Clicking the tab Follow is showing is no move.
        assert!(!f.user_moved(Some("a.rs")));
        assert_eq!(f.state(), FollowState::On);
        // A write queues, then the user clicks another tab: paused, and
        // the queued write never opens.
        f.on_write("b.rs".into(), t + Duration::from_millis(10));
        assert!(f.user_moved(Some("c.rs")));
        assert_eq!(f.state(), FollowState::Paused);
        assert_eq!(f.on_timer(t + FOLLOW_DEBOUNCE), None);
        let later = t + FOLLOW_DEBOUNCE * 2;
        assert_eq!(f.on_write("d.rs".into(), later), Step::Nothing);
        assert!(!f.user_moved(None), "already paused");
        // The toggle resumes; the next write opens, even the old file.
        assert_eq!(f.toggle(), FollowState::On);
        open_quiet(&mut f, "a.rs", later);
        // A scroll (no target) pauses too.
        assert!(f.user_moved(None));
        assert_eq!(f.state(), FollowState::Paused);
        // Off stays off.
        let mut off = Follow::default();
        assert!(!off.user_moved(Some("x.rs")));
        assert_eq!(off.state(), FollowState::Off);
    }

    #[test]
    fn turning_off_drops_the_pending_write() {
        let t = Instant::now();
        let mut f = on();
        f.on_write("a.rs".into(), t);
        f.on_write("b.rs".into(), t + Duration::from_millis(10));
        f.toggle();
        assert_eq!(f.on_timer(t + FOLLOW_DEBOUNCE), None);
    }

    #[test]
    fn starts_off_and_toggles() {
        let mut f = Follow::default();
        assert_eq!(f.state(), FollowState::Off, "every session starts off");
        assert_eq!(f.toggle(), FollowState::On);
        assert_eq!(f.toggle(), FollowState::Off);
        assert_eq!(FollowState::Paused.toggled(), FollowState::On, "resume");
        assert_eq!(FollowState::Paused.label(), Some("Paused"));
        assert_eq!(FollowState::On.label(), None);
    }
}
