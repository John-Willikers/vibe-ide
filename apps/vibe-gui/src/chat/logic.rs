//! Small pure rules of the chat view: footer labels, composer decisions,
//! the Agents tab's labels and the Console/Chat switch state.

use std::time::{Duration, Instant};

use vibe_proto::{ChatEvent, TurnResult, ViewMode};

// ---- footer labels -----------------------------------------------------------

/// `850ms`, `12.3s`, `2m 05s`, `1h 02m`.
pub fn duration_label(ms: u64) -> String {
    if ms < 1_000 {
        return format!("{ms}ms");
    }
    let secs = ms / 1_000;
    if secs < 60 {
        return format!("{:.1}s", ms as f64 / 1_000.0);
    }
    if secs < 3_600 {
        return format!("{}m {:02}s", secs / 60, secs % 60);
    }
    format!("{}h {:02}m", secs / 3_600, (secs % 3_600) / 60)
}

// ---- Agents tab ----------------------------------------------------------------

/// How long a sub-agent has run (`now_ms`: unix ms) or ran, if known.
pub fn agent_elapsed_ms(row: &super::model::AgentRow, now_ms: u64) -> Option<u64> {
    match row.state {
        super::model::AgentState::Running => row.started_at_ms.map(|s| now_ms.saturating_sub(s)),
        _ => row.duration_ms,
    }
}

/// `e` may change how many sub-agents run (the Agents tab's label): a
/// new `Task`/`Agent` call, a lifecycle event, a result or a turn's end.
pub fn changes_agent_count(e: &ChatEvent) -> bool {
    match e {
        ChatEvent::ToolUse { name, .. } => matches!(name.as_str(), "Task" | "Agent"),
        ChatEvent::ToolResult {
            parent_tool_use_id, ..
        } => parent_tool_use_id.is_none(),
        ChatEvent::AgentStarted { .. }
        | ChatEvent::AgentFinished { .. }
        | ChatEvent::TurnResult(_)
        | ChatEvent::Error { .. } => true,
        _ => false,
    }
}

/// A ticking elapsed time: whole seconds (`7s`), then as
/// [`duration_label`] (`2m 05s`).
pub fn elapsed_label(ms: u64) -> String {
    if ms < 60_000 {
        format!("{}s", ms / 1_000)
    } else {
        duration_label(ms)
    }
}

/// The Agents tab's tooltip: `2 running, 3 finished`.
pub fn agents_tab_tip(running: usize, total: usize) -> String {
    let done = total.saturating_sub(running);
    match (running, done) {
        (0, d) => format!("{d} sub-agent{} finished", if d == 1 { "" } else { "s" }),
        (r, 0) => format!("{r} sub-agent{} running", if r == 1 { "" } else { "s" }),
        (r, d) => format!("{r} running, {d} finished"),
    }
}

/// `950`, `12.4k`, `1.2M`.
pub fn tokens_label(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=999_999 => trim_point(format!("{:.1}", n as f64 / 1_000.0)) + "k",
        _ => trim_point(format!("{:.1}", n as f64 / 1_000_000.0)) + "M",
    }
}

fn trim_point(s: String) -> String {
    s.strip_suffix(".0").map(str::to_string).unwrap_or(s)
}

/// `$0.0123` under a dollar (4 decimals, so small turns show), else `$1.23`.
pub fn cost_label(micros: u64) -> String {
    let usd = micros as f64 / 1_000_000.0;
    if micros == 0 {
        "$0".into()
    } else if usd < 1.0 {
        format!("${usd:.4}")
    } else {
        format!("${usd:.2}")
    }
}

/// The pieces of a turn footer, in order: duration, tokens, cost.
pub fn footer_parts(r: &TurnResult, cost_delta_micros: Option<u64>) -> Vec<String> {
    let mut parts = vec![duration_label(r.duration_ms)];
    let input = r.input_tokens + r.cache_read_tokens + r.cache_creation_tokens;
    if input + r.output_tokens > 0 {
        parts.push(format!(
            "{} in · {} out",
            tokens_label(input),
            tokens_label(r.output_tokens)
        ));
    }
    match (cost_delta_micros, r.cost_usd_micros) {
        (Some(d), _) => parts.push(cost_label(d)),
        (None, Some(total)) => parts.push(format!("{} total", cost_label(total))),
        (None, None) => {}
    }
    parts
}

// ---- links -------------------------------------------------------------------

/// Whether a link in model output may be opened: plain web links only
/// (`file:`, `smb:`, `ms-settings:` and custom protocols could act on the
/// machine).
pub fn link_allowed(url: &str) -> bool {
    let u = url.trim_start().to_ascii_lowercase();
    u.starts_with("http://") || u.starts_with("https://")
}

/// Whether `base_url` sends audio (and the key) unencrypted to another
/// machine: `http://` to anything but a loopback host.
pub fn insecure_remote_http(base_url: &str) -> bool {
    let u = base_url.trim();
    let Some(rest) = u
        .get(..7)
        .filter(|p| p.eq_ignore_ascii_case("http://"))
        .map(|_| &u[7..])
    else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = if let Some(v6) = authority.strip_prefix('[') {
        v6.split(']').next().unwrap_or_default()
    } else {
        authority
            .rsplit_once('@')
            .map_or(authority, |(_, h)| h)
            .split(':')
            .next()
            .unwrap_or_default()
    };
    let host = host.to_ascii_lowercase();
    !(host == "localhost"
        || host == "::1"
        || host.starts_with("127.")
        || host.ends_with(".localhost"))
}

// ---- composer ----------------------------------------------------------------

/// Which buttons the composer shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ComposerButtons {
    pub send: bool,
    /// Send is enabled (something to send and a connection).
    pub send_enabled: bool,
    pub stop: bool,
}

/// While a turn runs, Stop replaces Send; typing something brings Send
/// back next to it (Claude queues the message for after the turn).
pub fn composer_buttons(
    running: bool,
    has_content: bool,
    connected: bool,
    busy: bool,
) -> ComposerButtons {
    ComposerButtons {
        send: !running || has_content,
        send_enabled: has_content && connected && !busy,
        stop: running,
    }
}

/// Stop shows only this long after a send: Send turns into Stop under the
/// pointer otherwise, and a double click (or a late second click) stops
/// the turn that was just sent.
pub const STOP_REVEAL_DELAY: Duration = Duration::from_millis(600);
/// Stop (button or Escape) does nothing for this long after a send.
pub const STOP_ARM_DELAY: Duration = Duration::from_millis(1000);

/// Keeps a send from being stopped by the click (or key) that sent it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StopGuard {
    last_send: Option<Instant>,
}

impl StopGuard {
    /// A message was sent (clicked, or the daemon took it) at `now`.
    pub fn sent(&mut self, now: Instant) {
        self.last_send = Some(now);
    }

    fn since(&self, now: Instant) -> Duration {
        self.last_send
            .map_or(Duration::MAX, |t| now.saturating_duration_since(t))
    }

    /// Stop may act (see [`STOP_ARM_DELAY`]).
    pub fn armed(&self, now: Instant) -> bool {
        self.since(now) >= STOP_ARM_DELAY
    }

    /// Stop is drawn (see [`STOP_REVEAL_DELAY`]).
    pub fn visible(&self, now: Instant) -> bool {
        self.since(now) >= STOP_REVEAL_DELAY
    }

    /// How long until Stop is armed (`None`: it is).
    pub fn arms_in(&self, now: Instant) -> Option<Duration> {
        STOP_ARM_DELAY
            .checked_sub(self.since(now))
            .filter(|d| !d.is_zero())
    }
}

/// What Escape in the chat does (after closing the voice popups).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscapeAction {
    /// Stop the running turn.
    Interrupt,
    Ignore,
}

/// Escape stops a running turn only with an empty composer (with a draft
/// it is too easy to press while editing) and once Stop is armed.
pub fn escape_action(running: bool, composer_empty: bool, armed: bool) -> EscapeAction {
    if running && composer_empty && armed {
        EscapeAction::Interrupt
    } else {
        EscapeAction::Ignore
    }
}

/// What a press of Enter in the composer does. The textarea already turns
/// Shift+Enter into a newline; plain Enter and Ctrl/Cmd+Enter submit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnterAction {
    Send,
    /// Nothing to send (or not possible now): ignore.
    Ignore,
}

pub fn enter_action(shift: bool, has_content: bool, connected: bool, busy: bool) -> EnterAction {
    if shift || !has_content || !connected || busy {
        EnterAction::Ignore
    } else {
        EnterAction::Send
    }
}

/// The composer's text as sent: trailing whitespace trimmed, `None` when
/// only whitespace.
pub fn message_text(raw: &str) -> Option<String> {
    let t = raw.trim_end();
    (!t.trim().is_empty()).then(|| t.trim_start_matches(['\n', '\r']).to_string())
}

// ---- Console / Chat ----------------------------------------------------------

/// A session's view and a switch in flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewSwitch {
    /// What the daemon says (`SessionInfo.view`).
    pub current: ViewMode,
    /// Asked for, not confirmed yet.
    pub pending: Option<ViewMode>,
    /// The daemon's switch waiting for the chat turn to end
    /// (`SessionInfo.pending_view`).
    pub after_turn: Option<ViewMode>,
    /// A request setting (`Some(Some(v))`) or cancelling (`Some(None)`)
    /// that wait is in flight (optimistic).
    pub deferring: Option<Option<ViewMode>>,
}

/// How to carry out a request for a view (see [`ViewSwitch::plan`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchPlan {
    /// Already there (or on the way): nothing to send.
    Nothing,
    /// `SwitchView`, shown right away.
    Now,
    /// `SwitchView` to the console while a chat turn runs: the daemon
    /// switches when the turn ends; the chat stays until then.
    AfterTurn,
    /// `SwitchView` back to the chat: cancels the wait.
    CancelAfterTurn,
}

impl ViewSwitch {
    pub fn new(current: ViewMode) -> Self {
        Self {
            current,
            pending: None,
            after_turn: None,
            deferring: None,
        }
    }

    /// The view the session moves to once its chat turn ends, if any.
    pub fn waiting(&self) -> Option<ViewMode> {
        self.deferring.unwrap_or(self.after_turn)
    }

    /// How to go to `to`, given whether a chat turn runs.
    pub fn plan(&self, to: ViewMode, chat_running: bool) -> SwitchPlan {
        if to == ViewMode::Chat && self.waiting() == Some(ViewMode::Console) {
            return SwitchPlan::CancelAfterTurn;
        }
        if self.shown() == to || self.waiting() == Some(to) {
            return SwitchPlan::Nothing;
        }
        if to == ViewMode::Console
            && self.current == ViewMode::Chat
            && self.pending.is_none()
            && chat_running
        {
            return SwitchPlan::AfterTurn;
        }
        SwitchPlan::Now
    }

    /// A request to wait for the turn (`Some`) or to stop waiting (`None`)
    /// goes out.
    pub fn defer(&mut self, to: Option<ViewMode>) {
        self.deferring = Some(to);
    }

    /// That request was answered (or failed): the daemon's word counts.
    pub fn deferred_done(&mut self, to: Option<ViewMode>) {
        if self.deferring == Some(to) {
            self.deferring = None;
        }
    }

    /// The daemon's `pending_view` changed.
    pub fn set_after_turn(&mut self, view: Option<ViewMode>) {
        self.after_turn = view;
    }

    /// What the center shows: the pending view right away (optimistic).
    pub fn shown(&self) -> ViewMode {
        self.pending.unwrap_or(self.current)
    }

    pub fn is_switching(&self) -> bool {
        self.pending.is_some()
    }

    /// The other view than the one shown (back to the chat while a
    /// switch waits for the turn: that cancels it).
    pub fn toggled(&self) -> ViewMode {
        if self.waiting() == Some(ViewMode::Console) {
            return ViewMode::Chat;
        }
        match self.shown() {
            ViewMode::Console => ViewMode::Chat,
            ViewMode::Chat => ViewMode::Console,
        }
    }

    /// Ask for `to`; returns false when nothing needs sending (already
    /// there, or that very switch is in flight).
    pub fn begin(&mut self, to: ViewMode) -> bool {
        if self.shown() == to {
            return false;
        }
        // Also when `to` is `current` (back before the first switch
        // landed): the daemon may already have switched, so it must hear
        // about it.
        self.pending = Some(to);
        true
    }

    /// The daemon's view changed (a `SessionUpdated`). Returns true when
    /// the view really moved (the views must react: history, re-attach).
    pub fn on_info(&mut self, view: ViewMode) -> bool {
        let moved = view != self.current;
        self.current = view;
        if moved {
            self.deferring = None;
        }
        if self.pending == Some(view) {
            self.pending = None;
        }
        moved
    }

    /// The request failed: back to what the daemon has.
    pub fn fail(&mut self) {
        self.pending = None;
        self.deferring = None;
    }

    /// The request for `to` was answered; clears the pending mark if it is
    /// still that one (the `SessionUpdated` reply carries the new view).
    pub fn done(&mut self, to: ViewMode) {
        if self.pending == Some(to) {
            self.pending = None;
        }
    }
}

/// How a message renders: as the main chat does, or compact (the Agents
/// tab's conversation view: text and thinking read top to bottom, each
/// tool call one line). The default is Compact: the Agents tab opens in
/// its conversation view, and the main chat always asks for Full.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RenderStyle {
    Full,
    #[default]
    Compact,
}

/// What a compact-mode thinking part shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThinkingLook {
    /// Redacted (empty) thinking that's over: nothing.
    Skip,
    /// Streaming with no text yet: the "Thinking…" shimmer.
    Shimmer,
    /// The text itself, live or not.
    Text,
}

/// What thinking `text` shows in compact mode (`live`: still streaming).
pub fn compact_thinking(text: &str, live: bool) -> ThinkingLook {
    match (text.trim().is_empty(), live) {
        (true, true) => ThinkingLook::Shimmer,
        (true, false) => ThinkingLook::Skip,
        (false, _) => ThinkingLook::Text,
    }
}

/// A compact-mode tool line's labels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolLine {
    /// The tool's display name ("Bash", "github · create_issue").
    pub name: String,
    /// What it does ("Run tests…" while running), unless that would only
    /// repeat the name.
    pub step: Option<String>,
    /// The Haiku one-liner, unless empty or the step again.
    pub summary: Option<String>,
}

/// The labels of a compact tool line for a call titled `title` doing
/// `step`, with its Haiku `summary`.
pub fn tool_line(title: &str, step: &str, summary: Option<&str>, running: bool) -> ToolLine {
    let step = step.trim();
    let step = (!step.is_empty() && step != title).then(|| {
        if running && !step.ends_with('…') {
            format!("{step}…")
        } else {
            step.to_string()
        }
    });
    let summary = summary
        .map(str::trim)
        .filter(|s| !s.is_empty() && Some(*s) != step.as_deref().map(|st| st.trim_end_matches('…')))
        .map(str::to_string);
    ToolLine {
        name: title.to_string(),
        step,
        summary,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_web_links_open() {
        assert!(link_allowed("https://docs.rs/gpui"));
        assert!(link_allowed("HTTP://example.com"));
        for bad in [
            "file:///etc/passwd",
            "smb://server/share",
            "ms-settings:privacy",
            "vscode://open?x",
            "javascript:alert(1)",
            "http:evil",
            "httpx://x",
            "/relative/path",
            "",
        ] {
            assert!(!link_allowed(bad), "{bad}");
        }
    }

    #[test]
    fn plain_http_to_another_host_is_flagged() {
        assert!(insecure_remote_http("http://stt.example.com/v1"));
        assert!(insecure_remote_http("http://10.0.0.5:8000/v1"));
        assert!(!insecure_remote_http("http://localhost:8000/v1"));
        assert!(!insecure_remote_http("http://127.0.0.1:9000/v1"));
        assert!(!insecure_remote_http("http://[::1]:9000/v1"));
        assert!(!insecure_remote_http("https://api.openai.com/v1"));
    }

    #[test]
    fn agent_labels() {
        use super::super::model::{AgentRow, AgentState};
        let mut row = AgentRow {
            tool_use_id: "t".into(),
            agent_id: String::new(),
            kind: "Explore".into(),
            description: String::new(),
            background: false,
            state: AgentState::Running,
            steps: 0,
            activity: None,
            started_at_ms: Some(10_000),
            duration_ms: None,
        };
        assert_eq!(agent_elapsed_ms(&row, 17_500), Some(7_500));
        // A client clock behind the daemon's.
        assert_eq!(agent_elapsed_ms(&row, 9_000), Some(0));
        row.state = AgentState::Done;
        assert_eq!(agent_elapsed_ms(&row, 17_500), None);
        row.duration_ms = Some(20_000);
        assert_eq!(agent_elapsed_ms(&row, 17_500), Some(20_000));
        assert_eq!(elapsed_label(7_500), "7s");
        assert_eq!(elapsed_label(125_000), "2m 05s");
        assert_eq!(agents_tab_tip(2, 2), "2 sub-agents running");
        assert_eq!(agents_tab_tip(0, 1), "1 sub-agent finished");
        assert_eq!(agents_tab_tip(1, 4), "1 running, 3 finished");
        let tool = |name: &str| ChatEvent::ToolUse {
            id: "m".into(),
            tool_use_id: "t".into(),
            name: name.into(),
            input_json: "{}".into(),
            parent_tool_use_id: None,
        };
        assert!(changes_agent_count(&tool("Agent")));
        assert!(!changes_agent_count(&tool("Bash")));
        assert!(!changes_agent_count(&ChatEvent::TextDelta {
            id: "m".into(),
            text: "x".into(),
        }));
    }

    #[test]
    fn durations() {
        assert_eq!(duration_label(850), "850ms");
        assert_eq!(duration_label(12_345), "12.3s");
        assert_eq!(duration_label(125_000), "2m 05s");
        assert_eq!(duration_label(3_720_000), "1h 02m");
    }

    #[test]
    fn tokens_and_costs() {
        assert_eq!(tokens_label(950), "950");
        assert_eq!(tokens_label(12_400), "12.4k");
        assert_eq!(tokens_label(2_000), "2k");
        assert_eq!(tokens_label(1_250_000), "1.2M");
        assert_eq!(cost_label(0), "$0");
        assert_eq!(cost_label(12_345), "$0.0123");
        assert_eq!(cost_label(1_234_567), "$1.23");
    }

    fn result(cost: Option<u64>) -> TurnResult {
        TurnResult {
            is_error: false,
            subtype: "success".into(),
            interrupted: false,
            duration_ms: 4_200,
            cost_usd_micros: cost,
            input_tokens: 1_000,
            output_tokens: 250,
            cache_read_tokens: 11_000,
            cache_creation_tokens: 0,
            num_turns: 2,
            text: String::new(),
        }
    }

    #[test]
    fn footer_shows_the_delta_or_the_total() {
        assert_eq!(
            footer_parts(&result(Some(90_000)), Some(30_000)),
            ["4.2s", "12k in · 250 out", "$0.0300"]
        );
        assert_eq!(
            footer_parts(&result(Some(90_000)), None),
            ["4.2s", "12k in · 250 out", "$0.0900 total"]
        );
        let mut r = result(None);
        r.input_tokens = 0;
        r.output_tokens = 0;
        r.cache_read_tokens = 0;
        assert_eq!(footer_parts(&r, None), ["4.2s"]);
    }

    #[test]
    fn composer_buttons_follow_the_turn() {
        let idle = composer_buttons(false, false, true, false);
        assert!(idle.send && !idle.send_enabled && !idle.stop);
        let ready = composer_buttons(false, true, true, false);
        assert!(ready.send && ready.send_enabled);
        let running = composer_buttons(true, false, true, false);
        assert!(!running.send && running.stop);
        let queue = composer_buttons(true, true, true, false);
        assert!(queue.send && queue.send_enabled && queue.stop);
        assert!(!composer_buttons(false, true, false, false).send_enabled);
        assert!(!composer_buttons(false, true, true, true).send_enabled);
    }

    #[test]
    fn enter_sends_only_when_possible() {
        assert_eq!(enter_action(false, true, true, false), EnterAction::Send);
        assert_eq!(enter_action(true, true, true, false), EnterAction::Ignore);
        assert_eq!(enter_action(false, false, true, false), EnterAction::Ignore);
        assert_eq!(enter_action(false, true, false, false), EnterAction::Ignore);
        assert_eq!(enter_action(false, true, true, true), EnterAction::Ignore);
    }

    #[test]
    fn message_text_trims() {
        assert_eq!(message_text("  \n "), None);
        assert_eq!(message_text("\nhi there  \n"), Some("hi there".into()));
        assert_eq!(message_text("  indented"), Some("  indented".into()));
    }

    #[test]
    fn view_switch_is_optimistic() {
        let mut v = ViewSwitch::new(ViewMode::Console);
        assert_eq!(v.toggled(), ViewMode::Chat);
        assert!(v.begin(ViewMode::Chat));
        assert!(v.is_switching());
        assert_eq!(v.shown(), ViewMode::Chat);
        assert!(!v.begin(ViewMode::Chat));
        assert!(v.on_info(ViewMode::Chat));
        assert!(!v.is_switching());
        assert!(!v.on_info(ViewMode::Chat));
        assert_eq!(v.shown(), ViewMode::Chat);
    }

    #[test]
    fn a_failed_switch_falls_back() {
        let mut v = ViewSwitch::new(ViewMode::Chat);
        v.begin(ViewMode::Console);
        v.fail();
        assert_eq!(v.shown(), ViewMode::Chat);
        // Another connection switched it meanwhile.
        v.begin(ViewMode::Console);
        assert!(v.on_info(ViewMode::Console));
        v.done(ViewMode::Console);
        assert_eq!(v.shown(), ViewMode::Console);
        assert!(!v.is_switching());
    }

    #[test]
    fn stop_waits_after_a_send() {
        let t0 = Instant::now();
        let mut g = StopGuard::default();
        assert!(g.armed(t0) && g.visible(t0), "nothing sent yet");
        assert_eq!(g.arms_in(t0), None);
        g.sent(t0);
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        // A double click lands well inside the guard.
        assert!(!g.armed(at(0)) && !g.visible(at(0)));
        assert!(!g.armed(at(250)) && !g.visible(at(250)));
        assert!(!g.armed(at(599)) && !g.visible(at(599)));
        // Stop fades in before it arms.
        assert!(g.visible(at(600)) && !g.armed(at(600)));
        assert!(!g.armed(at(999)));
        assert!(g.armed(at(1000)) && g.armed(at(5000)));
        assert_eq!(g.arms_in(at(400)), Some(Duration::from_millis(600)));
        assert_eq!(g.arms_in(at(1000)), None);
        // The daemon taking the message (an upload took a while) restarts it.
        g.sent(at(3000));
        assert!(!g.armed(at(3500)));
        assert!(g.armed(at(4000)));
        // A clock that went backwards never panics: still guarded.
        assert!(!g.armed(t0));
    }

    #[test]
    fn escape_interrupts_only_with_an_empty_composer() {
        use EscapeAction::*;
        assert_eq!(escape_action(true, true, true), Interrupt);
        assert_eq!(escape_action(true, false, true), Ignore, "a draft");
        assert_eq!(escape_action(true, true, false), Ignore, "just sent");
        assert_eq!(escape_action(false, true, true), Ignore, "nothing runs");
    }

    #[test]
    fn console_waits_for_the_turn_and_chat_cancels() {
        let mut v = ViewSwitch::new(ViewMode::Chat);
        assert_eq!(v.plan(ViewMode::Console, false), SwitchPlan::Now);
        assert_eq!(v.plan(ViewMode::Chat, true), SwitchPlan::Nothing);
        assert_eq!(v.plan(ViewMode::Console, true), SwitchPlan::AfterTurn);
        v.defer(Some(ViewMode::Console));
        // The chat stays; the toggle offers going back.
        assert_eq!(v.shown(), ViewMode::Chat);
        assert_eq!(v.waiting(), Some(ViewMode::Console));
        assert_eq!(v.toggled(), ViewMode::Chat);
        assert_eq!(v.plan(ViewMode::Console, true), SwitchPlan::Nothing);
        // The reply: the daemon waits too.
        v.set_after_turn(Some(ViewMode::Console));
        v.deferred_done(Some(ViewMode::Console));
        assert_eq!(v.waiting(), Some(ViewMode::Console));
        // "Stay in Chat".
        assert_eq!(v.plan(ViewMode::Chat, true), SwitchPlan::CancelAfterTurn);
        v.defer(None);
        assert_eq!(v.waiting(), None, "optimistic");
        assert_eq!(v.toggled(), ViewMode::Console);
        v.set_after_turn(None);
        v.deferred_done(None);
        assert_eq!(v.waiting(), None);

        // Waiting again; the turn ends and the daemon switches.
        v.defer(Some(ViewMode::Console));
        v.set_after_turn(Some(ViewMode::Console));
        v.deferred_done(Some(ViewMode::Console));
        v.set_after_turn(None);
        assert!(v.on_info(ViewMode::Console));
        assert_eq!(v.shown(), ViewMode::Console);
        assert_eq!(v.waiting(), None);
        assert_eq!(v.toggled(), ViewMode::Chat);
    }

    #[test]
    fn a_failed_deferred_switch_shows_the_daemons_state() {
        let mut v = ViewSwitch::new(ViewMode::Chat);
        v.defer(Some(ViewMode::Console));
        v.fail();
        assert_eq!(v.waiting(), None);
        assert_eq!(v.shown(), ViewMode::Chat);
    }

    #[test]
    fn switching_back_before_the_reply() {
        let mut v = ViewSwitch::new(ViewMode::Console);
        assert!(v.begin(ViewMode::Chat));
        assert!(v.begin(ViewMode::Console));
        assert_eq!(v.shown(), ViewMode::Console);
        // The first reply lands: the daemon moved to chat, the user wants
        // console (a request for it is in flight).
        v.on_info(ViewMode::Chat);
        assert_eq!(v.shown(), ViewMode::Console);
        v.on_info(ViewMode::Console);
        assert!(!v.is_switching());
    }

    #[test]
    fn compact_thinking_shows_text_live() {
        assert_eq!(compact_thinking("", true), ThinkingLook::Shimmer);
        assert_eq!(compact_thinking("  \n", true), ThinkingLook::Shimmer);
        assert_eq!(compact_thinking("", false), ThinkingLook::Skip);
        assert_eq!(compact_thinking("I'm checking", true), ThinkingLook::Text);
        assert_eq!(compact_thinking("I'm checking", false), ThinkingLook::Text);
    }

    #[test]
    fn tool_line_labels() {
        let l = tool_line("Bash", "Run tests", Some("All 12 pass"), false);
        assert_eq!(l.name, "Bash");
        assert_eq!(l.step.as_deref(), Some("Run tests"));
        assert_eq!(l.summary.as_deref(), Some("All 12 pass"));
        // Running: the step ends with an ellipsis (once).
        let l = tool_line("Bash", "Run tests", None, true);
        assert_eq!(l.step.as_deref(), Some("Run tests…"));
        assert_eq!(l.summary, None);
        let l = tool_line("Read", "Reading main.rs…", None, true);
        assert_eq!(l.step.as_deref(), Some("Reading main.rs…"));
        // No step, or one that only repeats the name.
        assert_eq!(tool_line("Task", "", None, false).step, None);
        assert_eq!(tool_line("TodoWrite", "TodoWrite", None, false).step, None);
        // A summary that's empty or the step again is dropped.
        assert_eq!(
            tool_line("Bash", "Run tests", Some("  "), false).summary,
            None
        );
        assert_eq!(
            tool_line("Bash", "Run tests", Some("Run tests"), true).summary,
            None
        );
    }
}
