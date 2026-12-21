//! Small pure rules of the chat view: footer labels, composer decisions
//! and the Console/Chat switch state.

use vibe_proto::{TurnResult, ViewMode};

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
}

impl ViewSwitch {
    pub fn new(current: ViewMode) -> Self {
        Self {
            current,
            pending: None,
        }
    }

    /// What the center shows: the pending view right away (optimistic).
    pub fn shown(&self) -> ViewMode {
        self.pending.unwrap_or(self.current)
    }

    pub fn is_switching(&self) -> bool {
        self.pending.is_some()
    }

    /// The other view than the one shown.
    pub fn toggled(&self) -> ViewMode {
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
        if self.pending == Some(view) {
            self.pending = None;
        }
        moved
    }

    /// The request failed: back to what the daemon has.
    pub fn fail(&mut self) {
        self.pending = None;
    }

    /// The request for `to` was answered; clears the pending mark if it is
    /// still that one (the `SessionUpdated` reply carries the new view).
    pub fn done(&mut self, to: ViewMode) {
        if self.pending == Some(to) {
            self.pending = None;
        }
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
}
