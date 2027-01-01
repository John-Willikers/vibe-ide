//! The Jarvis panel's state, kept from what the Jarvis tray app sends
//! over its pipe ([`vibe_client::jarvis`]): pure, unit tested.

use vibe_client::jarvis::{
    BrainState, ConvEntry, DebugEntry, DebugKind, Event, Health, HostState, PanelState, Status,
    VoiceSettings, VoiceState, VoiceView, Who,
};

/// Lines kept (the app sends at most about this many on subscribe).
pub const MAX_LINES: usize = 600;

/// The panel's tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tab {
    #[default]
    Conversation,
    Held,
    Jobs,
    Voice,
    Debug,
}

impl Tab {
    pub const ALL: [Tab; 5] = [
        Tab::Conversation,
        Tab::Held,
        Tab::Jobs,
        Tab::Voice,
        Tab::Debug,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Tab::Conversation => "Conversation",
            Tab::Held => "Held",
            Tab::Jobs => "Jobs",
            Tab::Voice => "Voice",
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

/// The voice's state in words.
pub fn voice_text(v: &VoiceView) -> String {
    let detail = v.detail.trim();
    match v.state {
        VoiceState::Off => "Voice: off (answers show as notifications)".into(),
        VoiceState::Ready => "Voice: ready".into(),
        VoiceState::Speaking => "Voice: speaking…".into(),
        VoiceState::Downloading if detail.is_empty() => "Voice: downloading the model…".into(),
        VoiceState::Downloading => format!("Voice: {detail}"),
        VoiceState::Broken if detail.is_empty() => {
            "Voice: can't speak; answers show as notifications".into()
        }
        VoiceState::Broken => {
            format!("Voice: can't speak ({detail}); answers show as notifications")
        }
    }
}

/// The label of the option `id` in `options` (`fallback` when it isn't
/// there, or `id` is empty).
pub fn option_label(
    options: &[vibe_client::jarvis::VoiceOption],
    id: &str,
    fallback: &str,
) -> String {
    options
        .iter()
        .find(|o| o.id == id && !id.is_empty())
        .map(|o| o.label.clone())
        .unwrap_or_else(|| fallback.to_string())
}

/// `settings` with the speed one step (0.1) up or down, kept in range.
pub fn step_speed(settings: &VoiceSettings, up: bool) -> VoiceSettings {
    let (lo, hi) = VoiceSettings::SPEEDS;
    let step = if up { 0.1 } else { -0.1 };
    let speed = ((settings.clamped_speed() + step) * 10.0).round() / 10.0;
    VoiceSettings {
        speed: speed.clamp(lo, hi),
        ..settings.clone()
    }
}

/// `1.2×`.
pub fn speed_label(speed: f32) -> String {
    format!("{speed:.1}\u{d7}")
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
        DebugKind::Voice => "voice",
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

/// The last conversation line (for a collapsed view / tests).
pub fn last_said(p: &PanelState) -> Option<&ConvEntry> {
    p.conversation.last()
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
            ..Default::default()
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
    fn voice_words_and_speed_steps() {
        let mut v = VoiceView::default();
        assert_eq!(voice_text(&v), "Voice: off (answers show as notifications)");
        v.state = VoiceState::Broken;
        v.detail = "no audio output device".into();
        assert_eq!(
            voice_text(&v),
            "Voice: can't speak (no audio output device); answers show as notifications"
        );
        v.state = VoiceState::Downloading;
        v.detail = "Downloading the Kokoro voice model… 40%".into();
        assert_eq!(
            voice_text(&v),
            "Voice: Downloading the Kokoro voice model… 40%"
        );
        let s = VoiceSettings::default();
        assert_eq!(step_speed(&s, true).speed, 1.1);
        assert_eq!(step_speed(&step_speed(&s, false), false).speed, 0.8);
        let fast = VoiceSettings {
            speed: 2.0,
            ..s.clone()
        };
        assert_eq!(step_speed(&fast, true).speed, 2.0);
        assert_eq!(speed_label(1.0), "1.0\u{d7}");
        let opts = vec![vibe_client::jarvis::VoiceOption {
            id: "bm_george".into(),
            label: "British man (George)".into(),
        }];
        assert_eq!(
            option_label(&opts, "bm_george", "Default"),
            "British man (George)"
        );
        assert_eq!(option_label(&opts, "", "Default"), "Default");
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
