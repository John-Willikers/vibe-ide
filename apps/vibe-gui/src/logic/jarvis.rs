//! The Jarvis panel's state, kept from what the Jarvis tray app sends
//! over its pipe ([`vibe_client::jarvis`]): pure, unit tested.

use vibe_client::jarvis::{
    BrainState, ConvEntry, DebugEntry, DebugKind, Event, Health, HostState, JobState, JobView,
    PanelState, Status, Who,
};
use vibe_proto::ProjectInfo;

/// Lines kept (the app sends at most about this many on subscribe).
pub const MAX_LINES: usize = 600;

/// The panel's tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tab {
    #[default]
    Conversation,
    Held,
    Jobs,
    Debug,
}

impl Tab {
    pub const ALL: [Tab; 4] = [Tab::Conversation, Tab::Held, Tab::Jobs, Tab::Debug];

    pub fn label(self) -> &'static str {
        match self {
            Tab::Conversation => "Conversation",
            Tab::Held => "Held",
            Tab::Jobs => "Jobs",
            Tab::Debug => "Debug log",
        }
    }
}

/// What an event did to the panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Applied {
    /// Something to redraw.
    pub changed: bool,
    /// The app asks for the panel to be shown.
    pub show: bool,
}

/// Apply `ev` to `state` (`None` until the first [`Event::Panel`]).
pub fn apply(state: &mut Option<PanelState>, ev: Event) -> Applied {
    match ev {
        Event::Panel(p) => {
            *state = Some(*p);
            Applied {
                changed: true,
                show: false,
            }
        }
        Event::ShowPanel => Applied {
            changed: false,
            show: true,
        },
        Event::Said(entry) => push(state, |p| push_capped(&mut p.conversation, entry)),
        Event::Debug(entry) => push(state, |p| push_capped(&mut p.debug, entry)),
        Event::Status(s) => push(state, |p| p.status = *s),
        // Replies to requests this panel didn't make (or did: the answer
        // also arrives as a `Said`).
        Event::Answer { .. } | Event::ToolResult { .. } => Applied::default(),
        // Handled by the app (#210's launch-or-switch), not the panel.
        Event::Open(_) => Applied::default(),
    }
}

fn push(state: &mut Option<PanelState>, f: impl FnOnce(&mut PanelState)) -> Applied {
    match state {
        Some(p) => {
            f(p);
            Applied {
                changed: true,
                show: false,
            }
        }
        None => Applied::default(),
    }
}

fn push_capped<T>(v: &mut Vec<T>, item: T) {
    if v.len() >= MAX_LINES {
        v.drain(..v.len() + 1 - MAX_LINES);
    }
    v.push(item);
}

/// The top-bar button's tooltip.
pub fn button_tip(s: &Status) -> String {
    let hosts_up = s.hosts.iter().filter(|h| h.state == HostState::Up).count();
    let base = match s.health {
        Health::Ok => "Jarvis".to_string(),
        Health::HostDown => "Jarvis: a host is down".to_string(),
        Health::BrainDown => "Jarvis: his brain (Claude) is down".to_string(),
    };
    format!("{base} ({hosts_up} of {} host(s) connected)", s.hosts.len())
}

/// The brain's state in words.
pub fn brain_text(s: &Status) -> String {
    let what = match s.brain.state {
        BrainState::Starting => "starting",
        BrainState::Ready => "ready",
        BrainState::Thinking => "thinking…",
        BrainState::Restarting => "restarting",
        BrainState::GaveUp => "stopped: it kept failing",
        BrainState::Missing => "Claude Code isn't installed",
    };
    let detail = s.brain.detail.trim();
    if detail.is_empty() || matches!(s.brain.state, BrainState::Ready | BrainState::Thinking) {
        format!("Brain: {what}")
    } else {
        format!("Brain: {what} ({detail})")
    }
}

/// A host's state in words.
pub fn host_state_text(state: HostState) -> &'static str {
    match state {
        HostState::Connecting => "connecting",
        HostState::Up => "connected",
        HostState::Down => "down",
        HostState::VersionMismatch => "needs a vibed update",
    }
}

/// Who said a line, for its label.
pub fn who_label(who: Who) -> &'static str {
    match who {
        Who::User => "You",
        Who::Jarvis => "Jarvis",
        Who::Notice => "Jarvis (notice)",
    }
}

/// A debug line's tag.
pub fn debug_tag(kind: DebugKind) -> &'static str {
    match kind {
        DebugKind::Heard => "heard",
        DebugKind::ToolCall => "tool call",
        DebugKind::ToolResult => "tool result",
        DebugKind::Event => "event",
        DebugKind::Host => "host",
        DebugKind::Brain => "brain",
        DebugKind::Action => "action",
    }
}

/// `at_ms` (Unix milliseconds) as a local clock time.
pub fn clock(at_ms: u64) -> String {
    use chrono::TimeZone as _;
    chrono::Local
        .timestamp_millis_opt(at_ms as i64)
        .single()
        .map(|t| t.format("%H:%M:%S").to_string())
        .unwrap_or_default()
}

/// `ms` as "45s", "3m 05s", "1h 02m".
pub fn duration_text(ms: u64) -> String {
    let s = ms / 1000;
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m {:02}s", s / 60, s % 60)
    } else {
        format!("{}h {:02}m", s / 3600, (s % 3600) / 60)
    }
}

/// A job's state in words, with how long it ran (or has been running,
/// at `now_ms`).
pub fn job_status_text(j: &JobView, now_ms: u64) -> String {
    let ran = |end: u64| duration_text(end.saturating_sub(j.started_ms));
    let retry = if j.attempts > 1 {
        format!(" (try {})", j.attempts)
    } else {
        String::new()
    };
    match j.state {
        JobState::Offered if j.awaiting_yes => "offered: waiting for your yes".into(),
        JobState::Offered => "offered".into(),
        JobState::Declined => "not run (no yes)".into(),
        JobState::Running => format!("running for {}{retry}", ran(now_ms)),
        JobState::Done => format!("done in {}{retry}", ran(j.finished_ms)),
        JobState::Failed if j.awaiting_yes => {
            format!("failed after {}{retry}: retry? say yes", ran(j.finished_ms))
        }
        JobState::Failed => format!("failed after {}{retry}", ran(j.finished_ms)),
    }
}

/// The jobs, newest first (the panel's order).
pub fn jobs_newest_first(s: &Status) -> impl Iterator<Item = &JobView> {
    s.jobs.iter().rev()
}

/// What the Jobs tab's count shows: jobs running or waiting for a yes.
pub fn jobs_active(s: &Status) -> usize {
    s.jobs
        .iter()
        .filter(|j| j.state == JobState::Running || j.awaiting_yes)
        .count()
}

/// A job's body text: the result, the error, or the request while it
/// has neither.
pub fn job_body(j: &JobView) -> &str {
    match j.state {
        JobState::Done if !j.result.trim().is_empty() => &j.result,
        JobState::Failed if !j.error.trim().is_empty() => &j.error,
        _ => &j.request,
    }
}

/// The last conversation line (for a collapsed view / tests).
pub fn last_said(p: &PanelState) -> Option<&ConvEntry> {
    p.conversation.last()
}

/// The project `q` names among `projects` (`--project`, Jarvis): its name
/// or id (any case), else the only one containing it; else why not.
pub fn pick_project<'a>(projects: &'a [ProjectInfo], q: &str) -> Result<&'a ProjectInfo, String> {
    let q = q.trim().to_lowercase();
    let exact: Vec<&ProjectInfo> = projects
        .iter()
        .filter(|p| p.name.to_lowercase() == q || p.id.to_lowercase() == q)
        .collect();
    let near: Vec<&ProjectInfo> = projects
        .iter()
        .filter(|p| p.name.to_lowercase().contains(&q) || p.id.to_lowercase().contains(&q))
        .collect();
    let pick = if exact.is_empty() { near } else { exact };
    match pick.as_slice() {
        [one] => Ok(one),
        [] => Err(format!("No project called \"{q}\" on this host.")),
        many => Err(format!(
            "\"{q}\" matches {} projects: {}.",
            many.len(),
            many.iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// The debug lines of `kind`.
pub fn debug_of(p: &PanelState, kind: DebugKind) -> impl Iterator<Item = &DebugEntry> {
    p.debug.iter().filter(move |d| d.kind == kind)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibe_client::jarvis::{BrainView, HostView};

    fn said(text: &str) -> Event {
        Event::Said(ConvEntry {
            at_ms: 1,
            who: Who::Jarvis,
            text: text.into(),
        })
    }

    #[test]
    fn events_before_the_panel_are_dropped_then_applied() {
        let mut s = None;
        assert!(!apply(&mut s, said("early")).changed);
        assert!(s.is_none());
        assert!(apply(&mut s, Event::Panel(Box::default())).changed);
        assert!(apply(&mut s, said("hi")).changed);
        assert_eq!(last_said(s.as_ref().unwrap()).unwrap().text, "hi");
        let a = apply(&mut s, Event::ShowPanel);
        assert!(a.show && !a.changed);
        apply(
            &mut s,
            Event::Debug(DebugEntry {
                kind: DebugKind::ToolCall,
                text: "list_hosts".into(),
                ..Default::default()
            }),
        );
        assert_eq!(
            debug_of(s.as_ref().unwrap(), DebugKind::ToolCall).count(),
            1
        );
    }

    #[test]
    fn projects_are_picked_by_name_or_id() {
        let p = |id: &str, name: &str| ProjectInfo {
            id: id.into(),
            name: name.into(),
            path: format!("/p/{id}"),
            branch: None,
            active_sessions: 0,
            last_opened: None,
            external: false,
            default_agent: None,
            share_transcripts: false,
            storage: None,
        };
        let list = [
            p("vibe-ide", "vibe-ide"),
            p("aos-godot", "AOS-Godot"),
            p("vibe-godot", "vibe-godot"),
        ];
        assert_eq!(pick_project(&list, "AOS-Godot").unwrap().id, "aos-godot");
        assert_eq!(pick_project(&list, " aos-GODOT ").unwrap().id, "aos-godot");
        assert_eq!(pick_project(&list, "ide").unwrap().id, "vibe-ide");
        // An exact match wins over others containing it.
        assert_eq!(pick_project(&list, "vibe-ide").unwrap().id, "vibe-ide");
        let e = pick_project(&list, "godot").unwrap_err();
        assert!(e.contains("matches 2 projects"), "{e}");
        assert!(
            pick_project(&list, "mars")
                .unwrap_err()
                .contains("No project")
        );
    }

    #[test]
    fn lines_are_capped() {
        let mut s = Some(PanelState::default());
        for i in 0..MAX_LINES + 10 {
            apply(&mut s, said(&i.to_string()));
        }
        let p = s.unwrap();
        assert_eq!(p.conversation.len(), MAX_LINES);
        assert_eq!(p.conversation[0].text, "10");
    }

    #[test]
    fn job_words() {
        assert_eq!(duration_text(45_000), "45s");
        assert_eq!(duration_text(185_000), "3m 05s");
        assert_eq!(duration_text(3_720_000), "1h 02m");
        let mut j = JobView {
            id: "j1".into(),
            state: JobState::Running,
            started_ms: 1_000,
            attempts: 1,
            request: "why?".into(),
            ..Default::default()
        };
        assert_eq!(job_status_text(&j, 66_000), "running for 1m 05s");
        assert_eq!(job_body(&j), "why?");
        j.state = JobState::Done;
        j.finished_ms = 11_000;
        j.result = "Because.".into();
        assert_eq!(job_status_text(&j, 99_000), "done in 10s");
        assert_eq!(job_body(&j), "Because.");
        j.state = JobState::Failed;
        j.error = "Overloaded".into();
        j.attempts = 2;
        j.awaiting_yes = true;
        assert_eq!(
            job_status_text(&j, 0),
            "failed after 10s (try 2): retry? say yes"
        );
        assert_eq!(job_body(&j), "Overloaded");
        let offered = JobView {
            id: "j2".into(),
            awaiting_yes: true,
            ..Default::default()
        };
        assert_eq!(
            job_status_text(&offered, 0),
            "offered: waiting for your yes"
        );
        let st = Status {
            jobs: vec![j, offered],
            ..Default::default()
        };
        assert_eq!(jobs_active(&st), 2);
        let order: Vec<&str> = jobs_newest_first(&st).map(|j| j.id.as_str()).collect();
        assert_eq!(order, ["j2", "j1"]);
    }

    #[test]
    fn status_words() {
        let mut st = Status {
            health: Health::HostDown,
            hosts: vec![
                HostView {
                    state: HostState::Up,
                    ..Default::default()
                },
                HostView {
                    state: HostState::Down,
                    ..Default::default()
                },
            ],
            brain: BrainView {
                state: BrainState::GaveUp,
                detail: "run claude".into(),
            },
            ..Default::default()
        };
        assert_eq!(
            button_tip(&st),
            "Jarvis: a host is down (1 of 2 host(s) connected)"
        );
        assert_eq!(
            brain_text(&st),
            "Brain: stopped: it kept failing (run claude)"
        );
        st.brain.state = BrainState::Ready;
        st.brain.detail = "sonnet".into();
        assert_eq!(brain_text(&st), "Brain: ready");
        assert_eq!(
            host_state_text(HostState::VersionMismatch),
            "needs a vibed update"
        );
    }
}
