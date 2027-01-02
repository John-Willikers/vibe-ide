//! The context snapshot put in front of every question to the brain: the
//! time, each host and whether it's connected, the sessions running, the
//! sub-agents running, recent events and held items. Small on purpose:
//! the tools give the details.

use vibe_client::jarvis::{HeldItem, HostState};

use crate::hosts::{Slot, is_running};
use crate::snapshot::{session_name, status_text};

/// Most running sessions listed.
pub const MAX_SESSIONS: usize = 30;
/// Most recent events listed (over all hosts).
pub const MAX_EVENTS: usize = 10;

/// `now` in America/Chicago (the user's time zone), else the system's.
pub fn now_text() -> String {
    let now = jiff::Timestamp::now();
    let tz =
        jiff::tz::TimeZone::get("America/Chicago").unwrap_or_else(|_| jiff::tz::TimeZone::system());
    now.to_zoned_datetime(tz)
        .strftime("%a %Y-%m-%d %H:%M %Z")
        .to_string()
}

/// `ms` (Unix milliseconds) as a Chicago clock time.
pub fn clock(ms: u64) -> String {
    let Ok(ts) = jiff::Timestamp::from_millisecond(ms as i64) else {
        return "?".into();
    };
    let tz =
        jiff::tz::TimeZone::get("America/Chicago").unwrap_or_else(|_| jiff::tz::TimeZone::system());
    ts.to_zoned_datetime(tz).strftime("%H:%M").to_string()
}

/// The snapshot for `hosts` and `held`, at `now`.
pub fn render(hosts: &[std::sync::Arc<Slot>], held: &[HeldItem], now: &str) -> String {
    let mut out = String::from("<context>\n");
    out.push_str(&format!("Now: {now}\n"));
    if hosts.is_empty() {
        out.push_str("Hosts: none known (the user hasn't connected Vibe IDE to any host yet).\n");
    } else {
        out.push_str("Hosts:\n");
    }
    let mut sessions = Vec::new();
    let mut agents = Vec::new();
    let mut events = Vec::new();
    let mut prompts = Vec::new();
    for slot in hosts {
        let label = slot.label();
        let s = slot.lock();
        let state = match s.state {
            HostState::Up => {
                let running = s.sessions.values().filter(|x| is_running(x)).count();
                format!(
                    "connected; {running} of {} session(s) running, {} project(s)",
                    s.sessions.len(),
                    s.projects.len()
                )
            }
            HostState::Connecting => "connecting".into(),
            HostState::Down => format!("DOWN ({})", crate::hub::clip(s.detail.trim(), 160)),
            HostState::VersionMismatch => {
                "unreachable: its vibed needs an update from Vibe IDE".into()
            }
        };
        out.push_str(&format!(
            "- {label} [host key {}]: {state}\n",
            slot.spec.key
        ));
        if s.state != HostState::Up {
            continue;
        }
        let project = |id: &str| {
            s.projects
                .iter()
                .find(|p| p.id == id)
                .map_or_else(|| id.to_string(), |p| p.name.clone())
        };
        for info in s.sessions.values().filter(|x| is_running(x)) {
            sessions.push(format!(
                "- [{label}] {} / \"{}\": {} ({:?} view, id {})",
                project(&info.project_id),
                session_name(info),
                status_text(&info.status),
                info.view,
                short_id(&info.id)
            ));
        }
        for a in s.agents.values() {
            let where_ = s
                .sessions
                .get(&a.session_id)
                .map_or_else(|| short_id(&a.session_id).to_string(), session_name);
            agents.push(format!(
                "- [{label}] {} in \"{where_}\"{}",
                a.what(),
                if a.background { " (background)" } else { "" }
            ));
        }
        for p in s.permissions.values() {
            let name = s
                .sessions
                .get(&p.session_id)
                .map_or_else(|| short_id(&p.session_id).to_string(), session_name);
            prompts.push(format!(
                "- [{label}] \"{name}\" (id {}) asks to use {}: {}",
                short_id(&p.session_id),
                p.tool_name,
                crate::hub::clip(p.summary.trim(), 160)
            ));
        }
        for e in &s.events {
            events.push((
                e.at_ms,
                format!("- [{label}] {} {}", clock(e.at_ms), e.line()),
            ));
        }
    }
    // Which host each project is on ("open vibe-ide": the server).
    if let Some(line) = crate::projects::context_line(hosts) {
        out.push_str(&line);
    }
    if !sessions.is_empty() {
        out.push_str("Running sessions:\n");
        let n = sessions.len();
        for line in sessions.into_iter().take(MAX_SESSIONS) {
            out.push_str(&line);
            out.push('\n');
        }
        if n > MAX_SESSIONS {
            out.push_str(&format!("- … and {} more\n", n - MAX_SESSIONS));
        }
    } else if !hosts.is_empty() {
        out.push_str("Running sessions: none\n");
    }
    if !prompts.is_empty() {
        out.push_str("Permission prompts waiting (answer_prompt answers them):\n");
        for line in prompts {
            out.push_str(&line);
            out.push('\n');
        }
    }
    if !agents.is_empty() {
        out.push_str("Sub-agents running:\n");
        for line in agents {
            out.push_str(&line);
            out.push('\n');
        }
    }
    if !events.is_empty() {
        events.sort_by_key(|(at, _)| *at);
        let skip = events.len().saturating_sub(MAX_EVENTS);
        out.push_str("Recent events (oldest first):\n");
        for (_, line) in events.into_iter().skip(skip) {
            out.push_str(&line);
            out.push('\n');
        }
    }
    if held.is_empty() {
        out.push_str("Held items: none\n");
    } else {
        out.push_str("Held items:\n");
        for h in held {
            out.push_str(&format!("- {} {}\n", clock(h.at_ms), h.text));
        }
    }
    out.push_str("</context>");
    out
}

/// `context` with `section` (lines, each ending in a newline) added at
/// its end, inside the `<context>` block.
pub fn with_section(context: String, section: &str) -> String {
    if section.is_empty() {
        return context;
    }
    match context.strip_suffix("</context>") {
        Some(head) => format!("{head}{section}</context>"),
        None => format!("{context}\n{section}"),
    }
}

/// The first 8 characters of a session id (what the tools accept).
pub fn short_id(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hosts::HostSpec;
    use crate::snapshot::tests::session;
    use vibe_client::Target;
    use vibe_proto::SessionStatus;

    #[test]
    fn the_snapshot_names_hosts_running_sessions_and_held_items() {
        let up = Slot::new(HostSpec {
            key: "devbox".into(),
            label: "server-1".into(),
            target: Target::Remote {
                host: "devbox".into(),
            },
        });
        {
            let mut s = up.lock();
            s.state = HostState::Up;
            for (id, title, status) in [
                ("aaaaaaaa-1", "Fix the parser", SessionStatus::Working),
                ("bbbbbbbb-2", "Old work", SessionStatus::Idle),
            ] {
                s.sessions.insert(id.into(), session(id, title, status));
            }
        }
        let down = Slot::new(HostSpec {
            key: "local".into(),
            label: "This computer".into(),
            target: Target::Local {
                state_dir: "/s".into(),
            },
        });
        {
            let mut s = down.lock();
            s.state = HostState::Down;
            s.detail = "the connection closed".into();
        }
        let held = [HeldItem {
            id: "h".into(),
            at_ms: 0,
            text: "CI failed on vibe-ide".into(),
        }];
        let text = render(&[up, down], &held, "Fri 2027-01-01 14:05 CST");
        assert!(
            text.starts_with("<context>\nNow: Fri 2027-01-01 14:05 CST\n"),
            "{text}"
        );
        assert!(
            text.contains("- server-1 [host key devbox]: connected; 1 of 2 session(s) running"),
            "{text}"
        );
        assert!(
            text.contains("- This computer [host key local]: DOWN (the connection closed)"),
            "{text}"
        );
        assert!(
            text.contains(
                "- [server-1] vibe-ide / \"Fix the parser\": working (Chat view, id aaaaaaaa)"
            ),
            "{text}"
        );
        assert!(!text.contains("Old work"), "{text}");
        assert!(text.contains("CI failed on vibe-ide"), "{text}");
        assert!(text.ends_with("</context>"));
    }

    #[test]
    fn chicago_time() {
        // 2027-01-01 00:00 UTC is 18:00 the day before in Chicago.
        assert_eq!(clock(1_798_761_600_000), "18:00");
    }
}
