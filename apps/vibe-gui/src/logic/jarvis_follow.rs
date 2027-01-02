//! Following Jarvis: when he starts something the user can look at (a
//! session, a Plan thread, an Epic), the GUI shows it
//! ([`vibe_client::jarvis::Event::Follow`]), per the Jarvis panel's
//! "Follow Jarvis" setting and never while the user is busy in the window
//! (a notice with Show instead). A follow never brings the window forward:
//! only an explicit "open Vibe IDE" (`open_gui`, [`OpenSource::OpenGui`])
//! does. Pure, unit tested.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use vibe_client::jarvis::{FollowOutcome, OpenProject};

/// Input in the window this recent: the user is busy there, a follow
/// only posts a notice.
pub const BUSY_FOR: Duration = Duration::from_secs(10);

/// The "Follow Jarvis" setting (the Jarvis panel; kept in the GUI's
/// settings).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FollowMode {
    /// Switch to it (a notice instead while the user is busy here).
    #[default]
    On,
    /// Only a notice with Show.
    NoticeOnly,
    /// Nothing.
    Off,
}

impl FollowMode {
    pub const ALL: [FollowMode; 3] = [Self::On, Self::NoticeOnly, Self::Off];

    pub fn label(self) -> &'static str {
        match self {
            Self::On => "Follow Jarvis",
            Self::NoticeOnly => "Notice only",
            Self::Off => "Off",
        }
    }

    /// The Jarvis panel header's button.
    pub fn short_label(self) -> &'static str {
        match self {
            Self::On => "Follow",
            Self::NoticeOnly => "Follow: notice",
            Self::Off => "Follow: off",
        }
    }
}

/// What to do with a follow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Show it (without bringing the window forward).
    Switch,
    /// A notice "Jarvis started X" with Show.
    Notice,
    /// Nothing.
    Skip,
}

impl Decision {
    /// What Jarvis is told.
    pub fn outcome(self) -> FollowOutcome {
        match self {
            Self::Switch => FollowOutcome::Switched,
            Self::Notice => FollowOutcome::Noticed,
            Self::Skip => FollowOutcome::Skipped,
        }
    }
}

/// What to do with a follow, and why (for Jarvis's debug log):
/// `since_input` is how long since the user last used this window (keys,
/// clicks, the mouse; `None`: not yet), `shown` whether it's on screen
/// already, `guard` why the GUI mustn't navigate away by itself now
/// ([`Guards::reason`]: a dialog or an unsent message would be lost, the
/// target is on another host...): then only a notice.
pub fn decide(
    mode: FollowMode,
    since_input: Option<Duration>,
    shown: bool,
    guard: Option<&str>,
) -> (Decision, String) {
    if mode == FollowMode::Off {
        return (Decision::Skip, "Follow Jarvis is off".into());
    }
    if shown {
        return (Decision::Skip, "already shown".into());
    }
    if mode == FollowMode::NoticeOnly {
        return (Decision::Notice, "set to notice only".into());
    }
    if let Some(why) = guard {
        return (Decision::Notice, why.to_string());
    }
    match since_input {
        Some(d) if d < BUSY_FOR => (
            Decision::Notice,
            format!("the user used the window {} s ago", d.as_secs()),
        ),
        _ => (Decision::Switch, String::new()),
    }
}

/// What the GUI is in the middle of, for a follow: anything here and it
/// only posts a notice (switching by itself would lose it, or isn't sure
/// to land).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Guards {
    /// Settings or Send feedback is open over the window.
    pub overlay: Option<&'static str>,
    /// The command palette is open.
    pub palette: bool,
    /// Not on a project or the project list (the Connect screen, a
    /// connection being made or failed).
    pub not_connected: bool,
    /// The follow's host isn't this one (a reconnect there may fail).
    pub other_host: bool,
    /// The follow's project isn't the open one (the workspace goes).
    pub other_project: bool,
    /// Why the open workspace can't be left as is: a dialog open, a draft
    /// being edited, a Plan thread reply being typed.
    pub workspace_busy: Option<String>,
    /// An unsent message in one of the open project's sessions (lost with
    /// the workspace).
    pub unsent: bool,
}

impl Guards {
    /// Why not to navigate now (`None`: go ahead).
    pub fn reason(&self) -> Option<String> {
        if let Some(o) = self.overlay {
            return Some(format!("{o} is open"));
        }
        if self.palette {
            return Some("the command palette is open".into());
        }
        if self.not_connected {
            return Some("Vibe IDE isn't on a project (Connect screen or connecting)".into());
        }
        if self.other_host {
            return Some("it's on another host".into());
        }
        if let Some(w) = &self.workspace_busy {
            return Some(w.clone());
        }
        if self.other_project && self.unsent {
            return Some("an unsent message in the open project".into());
        }
        None
    }
}

/// Who asked to open something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenSource {
    /// `vibe-gui --project` at start.
    CommandLine,
    /// Jarvis's `open_gui` ("open Vibe IDE on X"): the user asked for
    /// the window.
    OpenGui,
    /// Jarvis started something and the GUI follows (or the user
    /// clicked the notice's Show).
    Follow,
}

impl OpenSource {
    /// The window comes forward (activated, un-minimized): never for a
    /// follow, the user may be in a game.
    pub fn raises_window(self) -> bool {
        match self {
            Self::CommandLine | Self::OpenGui => true,
            Self::Follow => false,
        }
    }
}

/// What the GUI shows right now, to tell whether a follow's target is
/// on screen already.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Showing<'a> {
    /// The host's presence key (`None`: not connected).
    pub host: Option<&'a str>,
    /// The open project's id.
    pub project: Option<&'a str>,
    /// The session whose console or chat is shown.
    pub session: Option<&'a str>,
    /// The session whose Plan tab is shown.
    pub session_plan: Option<&'a str>,
    /// The Plan thread shown in the Plan tab.
    pub plan_thread: Option<&'a str>,
}

/// `id` names `full` (the whole id, or its first 8+ characters).
pub fn same_id(id: &str, full: &str) -> bool {
    id == full || (id.len() >= 8 && full.starts_with(id))
}

/// `open` is what `now` shows already.
pub fn already_shown(open: &OpenProject, now: &Showing) -> bool {
    if !open.host.is_empty() && now.host != Some(open.host.as_str()) {
        return false;
    }
    if now.project != Some(open.project.as_str()) {
        return false;
    }
    let is = |want: &Option<String>, shown: Option<&str>| match (want, shown) {
        (Some(w), Some(s)) => same_id(w, s),
        _ => false,
    };
    if open.plan_thread.is_some() {
        is(&open.plan_thread, now.plan_thread)
    } else if open.session_plan {
        is(&open.session, now.session_plan)
    } else if open.session.is_some() {
        is(&open.session, now.session)
    } else {
        true
    }
}

/// The notice's text.
pub fn notice_text(what: &str) -> String {
    let what = what.trim();
    if what.is_empty() {
        "Jarvis started something".into()
    } else {
        format!("Jarvis started {what}")
    }
}

/// How this GUI names itself to Jarvis.
pub fn gui_name(pid: u32, host: Option<&str>) -> String {
    match host.filter(|h| !h.is_empty()) {
        Some(h) => format!("vibe-gui {pid} on {h}"),
        None => format!("vibe-gui {pid}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);

    #[test]
    fn the_setting_and_recent_input_decide() {
        use Decision::*;
        use FollowMode::*;
        // Setting × input: never, 3 s ago, 30 s ago.
        let cases = [
            (On, None, Switch),
            (On, Some(3 * S), Notice),
            (On, Some(BUSY_FOR - Duration::from_millis(1)), Notice),
            (On, Some(BUSY_FOR), Switch),
            (On, Some(30 * S), Switch),
            (NoticeOnly, None, Notice),
            (NoticeOnly, Some(3 * S), Notice),
            (NoticeOnly, Some(30 * S), Notice),
            (Off, None, Skip),
            (Off, Some(3 * S), Skip),
            (Off, Some(30 * S), Skip),
        ];
        for (mode, since, want) in cases {
            assert_eq!(
                decide(mode, since, false, None).0,
                want,
                "{mode:?} {since:?}"
            );
            // Something that mustn't be lost: never a switch.
            let guarded = decide(mode, since, false, Some("a dialog is open"));
            let want = if want == Switch { Notice } else { want };
            assert_eq!(guarded.0, want, "{mode:?} {since:?} guarded");
        }
        assert_eq!(
            decide(On, Some(30 * S), false, Some("Settings is open")),
            (Notice, "Settings is open".to_string())
        );
        // Shown already: left be, whatever the setting.
        for mode in FollowMode::ALL {
            assert_eq!(decide(mode, None, true, None).0, Skip);
        }
        assert_eq!(
            decide(On, Some(3 * S), false, None).1,
            "the user used the window 3 s ago"
        );
        assert_eq!(decide(Off, None, true, None).1, "Follow Jarvis is off");
        assert_eq!(decide(On, None, true, None).1, "already shown");
        assert_eq!(Switch.outcome(), FollowOutcome::Switched);
        assert_eq!(Notice.outcome(), FollowOutcome::Noticed);
        assert_eq!(Skip.outcome(), FollowOutcome::Skipped);
    }

    #[test]
    fn guards_say_why_not_to_navigate() {
        assert_eq!(Guards::default().reason(), None);
        let g = |f: fn(&mut Guards)| {
            let mut x = Guards::default();
            f(&mut x);
            x.reason()
        };
        assert_eq!(
            g(|x| x.overlay = Some("Settings")).as_deref(),
            Some("Settings is open")
        );
        assert_eq!(
            g(|x| x.overlay = Some("Send feedback")).as_deref(),
            Some("Send feedback is open")
        );
        assert!(g(|x| x.palette = true).is_some());
        assert!(
            g(|x| x.not_connected = true)
                .unwrap()
                .contains("Connect screen")
        );
        assert_eq!(
            g(|x| x.other_host = true).as_deref(),
            Some("it's on another host")
        );
        assert_eq!(
            g(|x| x.workspace_busy = Some("a dialog is open".into())).as_deref(),
            Some("a dialog is open")
        );
        // An unsent message only matters when the workspace would go.
        assert_eq!(g(|x| x.unsent = true), None);
        assert!(
            g(|x| {
                x.unsent = true;
                x.other_project = true;
            })
            .is_some()
        );
        assert_eq!(g(|x| x.other_project = true), None);
    }

    #[test]
    fn a_follow_never_raises_the_window() {
        assert!(!OpenSource::Follow.raises_window());
        assert!(OpenSource::OpenGui.raises_window());
        assert!(OpenSource::CommandLine.raises_window());
    }

    #[test]
    fn the_setting_is_stored_by_name_and_defaults_on() {
        assert_eq!(FollowMode::default(), FollowMode::On);
        assert_eq!(
            serde_json::to_string(&FollowMode::NoticeOnly).unwrap(),
            "\"notice_only\""
        );
        let m: FollowMode = serde_json::from_str("\"off\"").unwrap();
        assert_eq!(m, FollowMode::Off);
    }

    #[test]
    fn already_shown_matches_host_project_and_view() {
        let session = OpenProject {
            host: "box".into(),
            project: "p1".into(),
            session: Some("abcd1234".into()),
            ..Default::default()
        };
        let mut now = Showing {
            host: Some("box"),
            project: Some("p1"),
            session: Some("abcd1234-5678"),
            ..Default::default()
        };
        assert!(already_shown(&session, &now));
        // Another host or project: not shown.
        assert!(!already_shown(
            &session,
            &Showing {
                host: Some("pc"),
                ..now
            }
        ));
        assert!(!already_shown(
            &session,
            &Showing {
                project: Some("p2"),
                ..now
            }
        ));
        // Its Plan tab wanted (an Epic): the console isn't it.
        let epic = OpenProject {
            session_plan: true,
            ..session.clone()
        };
        assert!(!already_shown(&epic, &now));
        now.session = None;
        now.session_plan = Some("abcd1234-5678");
        assert!(already_shown(&epic, &now));
        assert!(!already_shown(&session, &now));
        // A Plan thread.
        let thread = OpenProject {
            host: String::new(),
            project: "p1".into(),
            plan_thread: Some("feedbeef".into()),
            ..Default::default()
        };
        assert!(!already_shown(&thread, &now));
        now.plan_thread = Some("feedbeef-0000");
        assert!(already_shown(&thread, &now));
        // Short ids don't match by prefix.
        assert!(!same_id("abc", "abcd1234"));
    }

    #[test]
    fn notice_and_name_texts() {
        assert_eq!(
            notice_text("the session \"Fix it\" (demo on box, id abcd1234)"),
            "Jarvis started the session \"Fix it\" (demo on box, id abcd1234)"
        );
        assert_eq!(notice_text(" "), "Jarvis started something");
        assert_eq!(gui_name(42, Some("devbox")), "vibe-gui 42 on devbox");
        assert_eq!(gui_name(42, None), "vibe-gui 42");
    }
}
