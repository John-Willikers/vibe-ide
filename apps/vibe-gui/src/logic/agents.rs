//! Agent badges and attention rules (hook telemetry, Phase 4), and which
//! agent CLIs sessions can run (Phase 8).

use std::collections::BTreeMap;

use vibe_proto::{AgentInfo, AgentProtocol, AgentRef, ChangedFile, SessionStatus};

/// Number of badge colors for sub-agents ([`badge_color`] indexes them).
pub const BADGE_COLORS: usize = 8;

/// Palette slot for an agent's badge: `None` for the main agent (drawn
/// neutral), else a slot that depends only on the agent id, so an agent
/// keeps its color in every tab, row and session.
pub fn badge_color(agent: &AgentRef) -> Option<usize> {
    if agent.is_main() {
        return None;
    }
    // FNV-1a: stable across runs and builds.
    let h = agent.id.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    Some((h % BADGE_COLORS as u64) as usize)
}

/// The letter on a badge: `M` for main, else the first letter of the
/// agent type (`general-purpose` -> `G`), `?` if it has none.
pub fn badge_letter(agent: &AgentRef) -> char {
    if agent.is_main() {
        return 'M';
    }
    agent
        .kind
        .chars()
        .find(|c| c.is_alphanumeric())
        .map_or('?', |c| c.to_ascii_uppercase())
}

/// Tooltip: "main agent" or "<agent_type> (<short id>)".
pub fn badge_tooltip(agent: &AgentRef, uncertain: bool) -> String {
    let who = if agent.is_main() && agent.kind != AgentRef::MAIN {
        // An ACP agent's edits: `{ main, <agent name> }`.
        format!("{} (main agent)", agent.kind)
    } else if agent.is_main() {
        "main agent".to_string()
    } else {
        let short: String = agent.id.chars().take(7).collect();
        format!("{} ({short})", agent.kind)
    };
    if uncertain {
        format!("{who}, probably (parallel shell commands)")
    } else {
        who
    }
}

/// Every agent that touched any of `files`, main first, then in first-seen
/// order.
pub fn session_agents(files: &[ChangedFile]) -> Vec<AgentRef> {
    let mut out: Vec<AgentRef> = Vec::new();
    for a in files.iter().flat_map(|f| &f.agents) {
        if !out.contains(a) {
            out.push(a.clone());
        }
    }
    out.sort_by_key(|a| !a.is_main());
    out
}

/// Path -> (agents, uncertain) for files with any attribution.
pub fn by_path(files: &[ChangedFile]) -> BTreeMap<String, (Vec<AgentRef>, bool)> {
    files
        .iter()
        .filter(|f| !f.agents.is_empty())
        .map(|f| (f.path.clone(), (f.agents.clone(), f.uncertain)))
        .collect()
}

/// Whether `path` was touched by the agent with `agent_id`.
pub fn touched_by(files: &[ChangedFile], path: &str, agent_id: &str) -> bool {
    files
        .iter()
        .any(|f| f.path == path && f.agents.iter().any(|a| a.id == agent_id))
}

/// Why a session wants the user's attention.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attention {
    /// It finished a turn (Working -> Idle).
    Done,
    /// It is waiting for the user (anything -> NeedsInput).
    NeedsInput,
}

/// The attention a status change asks for: entering NeedsInput, or Idle
/// after working. First sight of a session (`prev == None`) never does.
pub fn attention(prev: Option<&SessionStatus>, next: &SessionStatus) -> Option<Attention> {
    let prev = prev?;
    if prev == next {
        return None;
    }
    match next {
        SessionStatus::NeedsInput => Some(Attention::NeedsInput),
        SessionStatus::Idle if matches!(prev, SessionStatus::Working | SessionStatus::Starting) => {
            Some(Attention::Done)
        }
        _ => None,
    }
}

/// Toast text for a session that wants attention. `label` is its tab
/// label (its title when it has one); `message` is the agent's own
/// notification text, if it sent one.
pub fn attention_text(label: &str, why: Attention, message: Option<&str>) -> String {
    let who = label;
    match (why, message.filter(|m| !m.trim().is_empty())) {
        (Attention::NeedsInput, Some(m)) => format!("{who}: {m}"),
        (Attention::NeedsInput, None) => format!("{who} needs your input"),
        (Attention::Done, _) => format!("{who} is done"),
    }
}

/// The agent Claude Code sessions run by default; other agents get a name
/// badge on their session tab.
pub const CLAUDE: &str = "claude";

/// Whether sessions of agent `name` are chat-only (ACP agents have no
/// console). Unknown agents aren't.
pub fn is_chat_only(agents: &[AgentInfo], name: &str) -> bool {
    agents
        .iter()
        .any(|a| a.name == name && a.protocol == AgentProtocol::Acp)
}

/// The name badge on a session tab: none for Claude Code.
pub fn tab_badge(agent: &str) -> Option<&str> {
    (agent != CLAUDE).then_some(agent)
}

/// Which agent the New session dialog preselects: the project's default,
/// else the daemon's, when it is listed and available.
pub fn preselect(agents: &[AgentInfo], project: Option<&str>, daemon: &str) -> Option<usize> {
    [project, Some(daemon)]
        .into_iter()
        .flatten()
        .find_map(|name| agents.iter().position(|a| a.name == name && a.available))
}

#[cfg(test)]
mod tests {
    use vibe_proto::FileStatus;

    use super::*;

    fn sub(id: &str, kind: &str) -> AgentRef {
        AgentRef {
            id: id.into(),
            kind: kind.into(),
        }
    }

    fn file(path: &str, agents: Vec<AgentRef>, uncertain: bool) -> ChangedFile {
        ChangedFile {
            path: path.into(),
            status: FileStatus::Modified,
            additions: 1,
            deletions: 0,
            agents,
            uncertain,
            stamp: 1,
        }
    }

    #[test]
    fn colors_are_stable_and_main_is_neutral() {
        assert_eq!(badge_color(&AgentRef::main()), None);
        let a = sub("a51a98a3dfe5dcabe", "general-purpose");
        let c = badge_color(&a).unwrap();
        assert!(c < BADGE_COLORS);
        // Depends on the id only.
        assert_eq!(badge_color(&sub("a51a98a3dfe5dcabe", "Explore")), Some(c));
        let distinct: std::collections::HashSet<_> = (0..64)
            .filter_map(|i| badge_color(&sub(&format!("agent{i}"), "x")))
            .collect();
        assert!(distinct.len() > BADGE_COLORS / 2, "spread: {distinct:?}");
    }

    #[test]
    fn letters_and_tooltips() {
        assert_eq!(badge_letter(&AgentRef::main()), 'M');
        assert_eq!(badge_letter(&sub("x", "general-purpose")), 'G');
        assert_eq!(badge_letter(&sub("x", "-plan")), 'P');
        assert_eq!(badge_letter(&sub("x", "")), '?');
        assert_eq!(badge_tooltip(&AgentRef::main(), false), "main agent");
        assert_eq!(
            badge_tooltip(&sub("a51a98a3dfe5dcabe", "general-purpose"), false),
            "general-purpose (a51a98a)"
        );
        assert!(badge_tooltip(&AgentRef::main(), true).contains("probably"));
        let gemini = AgentRef {
            id: "main".into(),
            kind: "gemini".into(),
        };
        assert_eq!(badge_tooltip(&gemini, false), "gemini (main agent)");
        assert_eq!(badge_letter(&gemini), 'M');
    }

    #[test]
    fn agents_of_a_session_main_first() {
        let files = vec![
            file("a", vec![sub("s1", "Explore")], false),
            file("b", vec![sub("s1", "Explore"), AgentRef::main()], false),
            file("c", vec![], false),
            file("d", vec![sub("s2", "Plan")], true),
        ];
        assert_eq!(
            session_agents(&files),
            [AgentRef::main(), sub("s1", "Explore"), sub("s2", "Plan")]
        );
        let map = by_path(&files);
        assert_eq!(map.len(), 3);
        assert!(map["d"].1);
        assert!(touched_by(&files, "b", "main"));
        assert!(!touched_by(&files, "a", "main"));
        assert!(!touched_by(&files, "zzz", "s1"));
    }

    #[test]
    fn attention_on_idle_after_work_and_on_needs_input() {
        use SessionStatus::*;
        assert_eq!(attention(None, &Idle), None);
        assert_eq!(attention(Some(&Working), &Idle), Some(Attention::Done));
        assert_eq!(attention(Some(&Starting), &Idle), Some(Attention::Done));
        assert_eq!(attention(Some(&Idle), &Idle), None);
        assert_eq!(attention(Some(&NeedsInput), &Idle), None);
        assert_eq!(attention(Some(&Exited { code: None }), &Idle), None);
        assert_eq!(
            attention(Some(&Working), &NeedsInput),
            Some(Attention::NeedsInput)
        );
        assert_eq!(
            attention(Some(&Idle), &NeedsInput),
            Some(Attention::NeedsInput)
        );
        assert_eq!(attention(Some(&NeedsInput), &NeedsInput), None);
        assert_eq!(attention(Some(&Idle), &Working), None);
    }

    #[test]
    fn toast_texts() {
        assert_eq!(
            attention_text("Session 1", Attention::Done, None),
            "Session 1 is done"
        );
        assert_eq!(
            attention_text(
                "Fix parser",
                Attention::NeedsInput,
                Some("Claude needs your permission")
            ),
            "Fix parser: Claude needs your permission"
        );
        assert_eq!(
            attention_text("Fix parser", Attention::NeedsInput, Some(" ")),
            "Fix parser needs your input"
        );
    }

    fn info(name: &str, protocol: AgentProtocol, available: bool) -> AgentInfo {
        AgentInfo {
            name: name.into(),
            command: name.into(),
            protocol,
            available,
            reason: None,
            builtin: true,
            config: vibe_proto::AgentConfig {
                name: name.into(),
                command: name.into(),
                protocol,
                args: vec![],
                resume_args: vec![],
                acp_args: vec![],
                claude_hooks: false,
                session_prompt: false,
            },
        }
    }

    #[test]
    fn chat_only_badges_and_preselection() {
        let agents = vec![
            info("claude", AgentProtocol::Claude, true),
            info("gemini", AgentProtocol::Acp, true),
            info("codex", AgentProtocol::Acp, false),
            info("aider", AgentProtocol::Pty, true),
        ];
        assert!(is_chat_only(&agents, "gemini"));
        assert!(!is_chat_only(&agents, "claude"));
        assert!(!is_chat_only(&agents, "aider"));
        assert!(!is_chat_only(&agents, "unknown"));
        assert_eq!(tab_badge("claude"), None);
        assert_eq!(tab_badge("gemini"), Some("gemini"));
        assert_eq!(preselect(&agents, Some("gemini"), "claude"), Some(1));
        // An unavailable project default falls back to the daemon's.
        assert_eq!(preselect(&agents, Some("codex"), "claude"), Some(0));
        assert_eq!(preselect(&agents, None, "aider"), Some(3));
        assert_eq!(preselect(&agents, None, "codex"), None);
    }
}
