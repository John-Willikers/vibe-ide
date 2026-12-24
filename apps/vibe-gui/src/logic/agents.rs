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
    /// It finished a turn (Working -> Idle), or the last background shell
    /// of one ended (Standby -> Idle).
    Done,
    /// It is waiting for the user (anything -> NeedsInput).
    NeedsInput,
}

/// The attention a status change asks for: entering NeedsInput, or Idle
/// after working or after Standby. Entering Standby doesn't: background
/// shells still run, and the toast waits for them. First sight of a
/// session (`prev == None`) never does.
pub fn attention(prev: Option<&SessionStatus>, next: &SessionStatus) -> Option<Attention> {
    let prev = prev?;
    if prev == next {
        return None;
    }
    match next {
        SessionStatus::NeedsInput => Some(Attention::NeedsInput),
        SessionStatus::Idle
            if matches!(
                prev,
                SessionStatus::Working | SessionStatus::Starting | SessionStatus::Standby { .. }
            ) =>
        {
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

/// Toast text for a background sub-agent of session `label` that finished
/// (`kind`: its agent type, like `epic-worker`), with `still_running`
/// others left. The session itself goes on: Claude picks up its result.
pub fn subagent_done_text(label: &str, kind: &str, still_running: u32) -> String {
    let kind = match kind.trim() {
        "" => "a sub-agent",
        k => k,
    };
    match still_running {
        0 => format!("{label}: {kind} finished"),
        n => format!("{label}: {kind} finished, {n} still running"),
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

/// Split an argument line as a shell would for plain words: spaces
/// separate, '…' and "…" group (no escapes inside single quotes, `\` escapes
/// the next char elsewhere). For the agent editor's args fields.
pub fn split_args(line: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\') | (None, '\\') => match chars.next() {
                Some(n) => cur.push(n),
                None => return Err("a trailing \\ escapes nothing".into()),
            },
            (Some(_), c) => cur.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                in_word = true;
            }
            (None, c) if c.is_whitespace() => {
                if in_word {
                    out.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            (None, c) => {
                cur.push(c);
                in_word = true;
            }
        }
        if quote.is_some() {
            in_word = true;
        }
    }
    if quote.is_some() {
        return Err("an opening quote isn't closed".into());
    }
    if in_word {
        out.push(cur);
    }
    Ok(out)
}

/// The inverse of [`split_args`] for display: words with spaces or
/// quotes are quoted.
pub fn join_args(args: &[String]) -> String {
    args.iter()
        .map(|a| {
            if !a.is_empty() && !a.chars().any(|c| c.is_whitespace() || "'\"\\".contains(c)) {
                a.clone()
            } else if !a.contains('\'') {
                format!("'{a}'")
            } else {
                format!("\"{}\"", a.replace('\\', "\\\\").replace('"', "\\\""))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Agent names the daemon accepts: letters, digits, `-` and `_`.
pub fn valid_agent_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// How to install a missing preset's command.
pub fn install_hint(name: &str, command: &str) -> Option<&'static str> {
    match (name, command) {
        ("gemini", _) | (_, "gemini") => Some("npm i -g @google/gemini-cli"),
        ("opencode", _) | (_, "opencode") => Some("npm i -g opencode-ai"),
        ("codex", _) | ("claude-acp", _) | (_, "npx") => {
            Some("runs through npx: install Node.js (npx fetches the adapter)")
        }
        ("claude", _) | (_, "claude") => Some("npm i -g @anthropic-ai/claude-code"),
        _ => None,
    }
}

/// Short protocol label for the agents list.
pub fn protocol_label(p: AgentProtocol) -> &'static str {
    match p {
        AgentProtocol::Pty => "terminal",
        AgentProtocol::Claude => "Claude Code",
        AgentProtocol::Acp => "ACP (chat)",
    }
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
    fn standby_toasts_only_when_the_last_shell_ends() {
        use SessionStatus::*;
        let one = Standby { shells: 1 };
        let two = Standby { shells: 2 };
        // Entering Standby: none.
        assert_eq!(attention(Some(&Working), &one), None);
        assert_eq!(attention(Some(&Starting), &one), None);
        // Fewer shells: none; the last one ends: Done.
        assert_eq!(attention(Some(&two), &one), None);
        assert_eq!(attention(Some(&one), &Idle), Some(Attention::Done));
        // A turn from Standby back to Standby: none.
        assert_eq!(attention(Some(&one), &Working), None);
        assert_eq!(attention(Some(&Working), &one), None);
        // Working -> Idle still is.
        assert_eq!(attention(Some(&Working), &Idle), Some(Attention::Done));
        // A permission prompt in Standby still asks.
        assert_eq!(
            attention(Some(&one), &NeedsInput),
            Some(Attention::NeedsInput)
        );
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
        assert_eq!(
            subagent_done_text("AI math helper", "epic-worker", 2),
            "AI math helper: epic-worker finished, 2 still running"
        );
        assert_eq!(
            subagent_done_text("Session 3", "epic-worker", 0),
            "Session 3: epic-worker finished"
        );
        assert_eq!(
            subagent_done_text("Session 3", "", 0),
            "Session 3: a sub-agent finished"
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

    #[test]
    fn args_split_and_join() {
        let v = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(split_args("").unwrap(), Vec::<String>::new());
        assert_eq!(split_args("  --acp  -y ").unwrap(), v(&["--acp", "-y"]));
        assert_eq!(
            split_args(r#"-p "two words" 'it''s' a\ b {session_id}"#).unwrap(),
            v(&["-p", "two words", "its", "a b", "{session_id}"])
        );
        assert_eq!(split_args("''").unwrap(), v(&[""]));
        assert!(split_args("'open").is_err());
        assert!(split_args("x\\").is_err());
        for args in [
            v(&["--acp"]),
            v(&["two words", "it's", "say \"hi\"", "", "back\\slash"]),
        ] {
            assert_eq!(
                split_args(&join_args(&args)).unwrap(),
                args,
                "{}",
                join_args(&args)
            );
        }
    }

    #[test]
    fn names_and_hints() {
        assert!(valid_agent_name("gemini-2_5"));
        assert!(!valid_agent_name(""));
        assert!(!valid_agent_name("my agent"));
        assert!(!valid_agent_name("a/b"));
        assert_eq!(
            install_hint("gemini", "gemini"),
            Some("npm i -g @google/gemini-cli")
        );
        assert_eq!(
            install_hint("opencode", "opencode"),
            Some("npm i -g opencode-ai")
        );
        assert!(install_hint("codex", "npx").unwrap().contains("npx"));
        assert_eq!(install_hint("mine", "/opt/bin/mine"), None);
        assert_eq!(protocol_label(AgentProtocol::Acp), "ACP (chat)");
    }
}
