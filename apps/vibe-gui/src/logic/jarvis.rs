//! The Jarvis panel's state, kept from what the Jarvis tray app sends
//! over its pipe ([`vibe_client::jarvis`]): pure, unit tested.

use vibe_client::jarvis::{
    BrainState, ConvEntry, DebugEntry, DebugKind, EarsSettings, EarsState, EarsView, Event, Health,
    HostState, JobState, JobView, PanelState, Status, VoiceSettings, VoiceState, VoiceView, Who,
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
    Voice,
    Ears,
    Safety,
    Debug,
}

impl Tab {
    pub const ALL: [Tab; 7] = [
        Tab::Conversation,
        Tab::Held,
        Tab::Jobs,
        Tab::Voice,
        Tab::Ears,
        Tab::Safety,
        Tab::Debug,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Tab::Conversation => "Conversation",
            Tab::Held => "Held",
            Tab::Jobs => "Jobs",
            Tab::Voice => "Voice",
            Tab::Ears => "Ears",
            Tab::Safety => "Safety",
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
        // Gist cards are kept by the hover cache, not the panel.
        Event::Answer { .. } | Event::ToolResult { .. } | Event::Gist { .. } => Applied::default(),
        // Handled by the app (#210's launch-or-switch, following Jarvis),
        // not the panel.
        Event::Open(_) | Event::Follow(_) => Applied::default(),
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

/// The ears' state in words (`now_ms`: for the mute).
pub fn ears_text(e: &EarsView, now_ms: u64) -> String {
    let detail = e.detail.trim();
    let with = |s: &str| {
        if detail.is_empty() {
            s.to_string()
        } else {
            format!("{s} ({detail})")
        }
    };
    let mut t = match e.state {
        EarsState::Off => "Ears: off (typed questions only)".to_string(),
        EarsState::Starting => "Ears: starting…".to_string(),
        EarsState::Downloading if detail.is_empty() => "Ears: downloading the models…".into(),
        EarsState::Downloading => format!("Ears: {detail}"),
        EarsState::Listening if e.conversation => {
            "Ears: listening (conversation: no wake word needed)".to_string()
        }
        EarsState::Hearing if e.conversation => "Ears: hearing you… (conversation)".to_string(),
        EarsState::Listening if e.follow_up => "Ears: listening for your answer".to_string(),
        EarsState::Listening => "Ears: listening for \"hey Jarvis\"".to_string(),
        EarsState::Hearing => "Ears: hearing you…".to_string(),
        EarsState::Enrolling => "Ears: learning your voice…".to_string(),
        EarsState::MicLost => with("Ears: no microphone"),
        EarsState::Broken => with("Ears: can't listen"),
    };
    if e.muted_until_ms > now_ms {
        t.push_str(&format!(
            " · wake word muted till {} (the hotkey still works)",
            clock(e.muted_until_ms)
        ));
    }
    t
}

/// The voiceprint in words.
pub fn enrolled_text(e: &EarsView) -> &'static str {
    if e.enrolled {
        "Knows your voice: other voices are ignored."
    } else {
        "Doesn't know your voice yet: anyone saying \"hey Jarvis\" wakes him."
    }
}

/// Push-to-talk hotkeys to pick from ("" none).
pub const HOTKEY_PRESETS: [&str; 7] = [
    "Ctrl+Alt+J",
    "Ctrl+Shift+Space",
    "Ctrl+Alt+Space",
    "Alt+`",
    "F13",
    "Pause",
    "",
];

/// A hotkey for showing ("" is none).
pub fn hotkey_label(spec: &str) -> String {
    if spec.trim().is_empty() {
        "None".into()
    } else {
        spec.trim().to_string()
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

/// The Voice menu for an engine's `voices` (its default first) with
/// `picked` chosen: the entries `(id, label)` (the default once, as
/// "… (default)" with an empty id, then every other voice), the entry to
/// check, and the button's label.
pub fn voice_menu(
    voices: &[vibe_client::jarvis::VoiceOption],
    picked: &str,
    fixed_list: bool,
) -> (Vec<(String, String)>, String, String) {
    let default = voices
        .first()
        .map(|o| format!("{} (default)", o.label))
        .unwrap_or_else(|| "Default".into());
    let mut entries = vec![(String::new(), default.clone())];
    entries.extend(
        voices
            .iter()
            .skip(1)
            .map(|o| (o.id.clone(), o.label.clone())),
    );
    // The default picked by name is the default; so, with a fixed voice
    // list (Kokoro), is a voice the engine no longer has (v0.19's "af"):
    // the engine speaks its default. An ElevenLabs voice id pasted in may
    // not be listed and is still used: it shows as itself.
    let known = voices.iter().skip(1).any(|o| o.id == picked);
    let is_default = voices.first().is_some_and(|d| d.id == picked);
    let current = if picked.is_empty() || is_default || (!known && fixed_list) {
        String::new()
    } else {
        picked.to_string()
    };
    let label = if current.is_empty() {
        default
    } else {
        option_label(voices, &current, &current)
    };
    (entries, current, label)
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

/// Whether `settings` pick the ElevenLabs cloud voice (its key fields show).
pub fn is_elevenlabs(settings: &VoiceSettings) -> bool {
    settings.engine == vibe_client::jarvis::ELEVENLABS_TTS_ENGINE
}

/// `base` with the Voice tab's ElevenLabs fields: the key, the variable
/// naming it (empty: none), and a voice id pasted in (empty: the voice
/// picked stays).
pub fn with_elevenlabs(
    base: &VoiceSettings,
    key: &str,
    key_env: &str,
    voice_id: &str,
) -> VoiceSettings {
    let opt = |s: &str| Some(s.trim().to_string()).filter(|s| !s.is_empty());
    let mut s = base.clone();
    s.elevenlabs.api_key = opt(key);
    s.elevenlabs.api_key_env = opt(key_env);
    if let Some(v) = opt(voice_id) {
        s.voice = v;
    }
    s
}

/// `base` with the Ears tab's cloud speech-to-text key fields: the key
/// and the variable naming it (empty: none).
pub fn with_cloud_stt(base: &EarsSettings, key: &str, key_env: &str) -> EarsSettings {
    let opt = |s: &str| Some(s.trim().to_string()).filter(|s| !s.is_empty());
    let mut s = base.clone();
    s.cloud_stt.api_key = opt(key);
    s.cloud_stt.api_key_env = opt(key_env);
    s
}

/// The Ears tab's line about what hears his lines.
pub fn stt_text(e: &EarsView) -> String {
    if e.stt.trim().is_empty() {
        "Speech to text: not known yet.".into()
    } else {
        format!("Speech to text now: {}.", e.stt.trim())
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
        DebugKind::Gist => "gist",
        DebugKind::Voice => "voice",
        DebugKind::Ears => "ears",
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

/// The Held tab's line above its list: held since when (and how to get
/// them), or why he keeps quiet; `None` with nothing waiting.
pub fn held_text(s: &Status) -> Option<String> {
    if s.held.is_empty() {
        return None;
    }
    let h = &s.hold;
    if h.held_since_ms > 0 {
        let mut t = format!(
            "Held since {} (\"not right now\"). Say \"what you got?\" or press Go ahead when \
             you're ready.",
            clock(h.held_since_ms)
        );
        if h.reminded {
            t.push_str(" He chimed once to remind you.");
        }
        return Some(t);
    }
    if !h.quiet.trim().is_empty() {
        return Some(format!("Keeping quiet: {}.", h.quiet.trim()));
    }
    Some("Coming up next.".into())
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

/// How long a hover card is kept before Jarvis is asked again.
pub const GIST_TTL: std::time::Duration = std::time::Duration::from_secs(60);

/// A card asked for at `fetched` is still good at `now`.
pub fn gist_fresh(fetched: std::time::Instant, now: std::time::Instant) -> bool {
    now.saturating_duration_since(fetched) < GIST_TTL
}

/// A gist card as the hover shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GistLines {
    /// "Jarvis's card · plan thread · ended".
    pub header: String,
    /// What it's for, where it stands.
    pub intent: Vec<String>,
    /// "dale · dialogue · tavern" (empty without keywords).
    pub keywords: String,
}

/// The hover's lines for `c`.
pub fn gist_lines(c: &vibe_client::jarvis::GistCard) -> GistLines {
    let mut header = format!("Jarvis's card · {}", c.kind.noun());
    if c.ended {
        header.push_str(" · ended");
    }
    GistLines {
        header,
        intent: c
            .intent
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect(),
        keywords: c
            .keywords
            .iter()
            .take(10)
            .cloned()
            .collect::<Vec<_>>()
            .join(" · "),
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
    fn ears_words() {
        let mut e = EarsView::default();
        assert_eq!(ears_text(&e, 0), "Ears: off (typed questions only)");
        e.state = EarsState::Listening;
        assert_eq!(ears_text(&e, 0), "Ears: listening for \"hey Jarvis\"");
        e.follow_up = true;
        assert_eq!(ears_text(&e, 0), "Ears: listening for your answer");
        e.conversation = true;
        assert!(ears_text(&e, 0).starts_with("Ears: listening (conversation"));
        e.state = EarsState::Hearing;
        assert_eq!(ears_text(&e, 0), "Ears: hearing you… (conversation)");
        e.conversation = false;
        e.state = EarsState::MicLost;
        e.detail = "the device was unplugged".into();
        assert_eq!(
            ears_text(&e, 0),
            "Ears: no microphone (the device was unplugged)"
        );
        e.muted_until_ms = 10_000;
        assert!(ears_text(&e, 5_000).contains("muted till"));
        assert!(!ears_text(&e, 20_000).contains("muted"));
        assert!(enrolled_text(&e).starts_with("Doesn't"));
        e.enrolled = true;
        assert!(enrolled_text(&e).starts_with("Knows"));
        assert_eq!(hotkey_label(""), "None");
        assert!(HOTKEY_PRESETS.contains(&vibe_client::jarvis::DEFAULT_HOTKEY));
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
        // From the 1.2× default.
        let s = VoiceSettings::default();
        assert_eq!(s.speed, VoiceSettings::DEFAULT_SPEED);
        assert_eq!(step_speed(&s, true).speed, 1.3);
        assert_eq!(step_speed(&step_speed(&s, false), false).speed, 1.0);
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
    fn the_voice_menu_lists_every_voice_once() {
        let v = |id: &str, label: &str| vibe_client::jarvis::VoiceOption {
            id: id.into(),
            label: label.into(),
        };
        let voices = vec![
            v("am_michael", "Michael (American man), grade C+"),
            v("af_heart", "Heart (American woman), grade A"),
            v("bm_george", "George (British man), grade C"),
        ];
        let (entries, current, label) = voice_menu(&voices, "", true);
        assert_eq!(
            entries,
            [
                (
                    String::new(),
                    "Michael (American man), grade C+ (default)".to_string()
                ),
                (
                    "af_heart".to_string(),
                    "Heart (American woman), grade A".to_string()
                ),
                (
                    "bm_george".to_string(),
                    "George (British man), grade C".to_string()
                ),
            ]
        );
        assert_eq!(current, "");
        assert_eq!(label, "Michael (American man), grade C+ (default)");
        // The default picked by name checks the default entry.
        let (_, current, label) = voice_menu(&voices, "am_michael", true);
        assert_eq!(current, "");
        assert!(label.ends_with("(default)"));
        let (_, current, label) = voice_menu(&voices, "bm_george", true);
        assert_eq!(current, "bm_george");
        assert_eq!(label, "George (British man), grade C");
        // A stale voice (v0.19's "af") shows, and checks, the default.
        let (_, current, label) = voice_menu(&voices, "af", true);
        assert_eq!(current, "");
        assert_eq!(label, "Michael (American man), grade C+ (default)");
        // A pasted ElevenLabs id, not listed, is still the one used.
        let (_, current, label) = voice_menu(&voices, "JBFqnCBsd6RMkjVDRZzb", false);
        assert_eq!(current, "JBFqnCBsd6RMkjVDRZzb");
        assert_eq!(label, "JBFqnCBsd6RMkjVDRZzb");
        assert_eq!(
            voice_menu(&[], "", true).0,
            [(String::new(), "Default".into())]
        );
    }

    #[test]
    fn elevenlabs_fields_fill_the_settings() {
        let base = VoiceSettings {
            engine: vibe_client::jarvis::ELEVENLABS_TTS_ENGINE.into(),
            voice: "JBFqnCBsd6RMkjVDRZzb".into(),
            ..Default::default()
        };
        assert!(is_elevenlabs(&base));
        assert!(!is_elevenlabs(&VoiceSettings::default()));
        let s = with_elevenlabs(&base, " sk_abc ", "", "");
        assert_eq!(s.elevenlabs.api_key.as_deref(), Some("sk_abc"));
        assert_eq!(s.elevenlabs.api_key_env, None);
        assert_eq!(s.voice, base.voice);
        let s = with_elevenlabs(&s, "", "MY_KEY", "customVoice123");
        assert_eq!(s.elevenlabs.api_key, None);
        assert_eq!(s.elevenlabs.api_key_env.as_deref(), Some("MY_KEY"));
        assert_eq!(s.voice, "customVoice123");
        // The key never shows in a debug print.
        let s = with_elevenlabs(&base, "sk_secret", "", "");
        assert!(!format!("{s:?}").contains("sk_secret"));
    }

    #[test]
    fn cloud_stt_fields_fill_the_settings() {
        let base = EarsSettings {
            stt: vibe_client::jarvis::SttChoice::Cloud,
            ..Default::default()
        };
        let s = with_cloud_stt(&base, " sk-or-1 ", "");
        assert_eq!(s.cloud_stt.api_key.as_deref(), Some("sk-or-1"));
        assert_eq!(s.cloud_stt.api_key_env, None);
        let s = with_cloud_stt(&s, "", "MY_STT_KEY");
        assert_eq!(s.cloud_stt.api_key, None);
        assert_eq!(s.cloud_stt.api_key_env.as_deref(), Some("MY_STT_KEY"));
        assert!(!format!("{:?}", with_cloud_stt(&base, "sk-secret", "")).contains("sk-secret"));
        let e = EarsView {
            stt: "local (dictation is local)".into(),
            ..Default::default()
        };
        assert_eq!(
            stt_text(&e),
            "Speech to text now: local (dictation is local)."
        );
        assert!(stt_text(&EarsView::default()).contains("not known"));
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

    #[test]
    fn held_words() {
        use vibe_client::jarvis::{HeldItem, HoldView};
        let mut st = Status::default();
        assert_eq!(held_text(&st), None);
        st.held.push(HeldItem {
            id: "1".into(),
            at_ms: 0,
            text: "Fix the parser is done, boss.".into(),
        });
        assert_eq!(held_text(&st).unwrap(), "Coming up next.");
        st.hold.quiet = "you're away".into();
        assert_eq!(held_text(&st).unwrap(), "Keeping quiet: you're away.");
        st.hold = HoldView {
            held_since_ms: 1,
            reminded: true,
            quiet: String::new(),
        };
        let t = held_text(&st).unwrap();
        assert!(t.starts_with("Held since "), "{t}");
        assert!(t.contains("what you got?"), "{t}");
        assert!(t.ends_with("He chimed once to remind you."), "{t}");
    }

    #[test]
    fn gist_cards_for_the_hover() {
        use vibe_client::jarvis::{GistCard, WorkKind};
        let mut c = GistCard {
            kind: WorkKind::PlanThread,
            intent: "Inventory redesign.\n\n  Two drafts so far. ".into(),
            keywords: vec!["inventory".into(), "items".into()],
            ..Default::default()
        };
        let l = gist_lines(&c);
        assert_eq!(l.header, "Jarvis's card · plan thread");
        assert_eq!(l.intent, ["Inventory redesign.", "Two drafts so far."]);
        assert_eq!(l.keywords, "inventory · items");
        c.ended = true;
        c.kind = WorkKind::Session;
        assert_eq!(gist_lines(&c).header, "Jarvis's card · session · ended");
        let t = std::time::Instant::now();
        assert!(gist_fresh(t, t + std::time::Duration::from_secs(5)));
        assert!(!gist_fresh(t, t + GIST_TTL));
    }
}
