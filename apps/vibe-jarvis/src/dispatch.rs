//! Spinning up work on a project's open issues ("work on the open issues
//! on vibe-ide", "start the Jarvis epic"): `list_issues` reads the same
//! list as the GUI's Issues tab (`ListIssues`), `start_issue_work` starts
//! the GUI's "session from issue" (`StartIssueSession`: the issue linked,
//! an Epic coordinator for an epic) on the host with the most room
//! ([`pick_host`], the one place the rule lives, next to
//! [`crate::escalate::score`]'s rubric). One session is everyday; several
//! at once (a batch) runs when the user asked for
//! it in so many words, and is held for their yes otherwise.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use vibe_proto::{ClientMsg, IssueInfo, IssueList, IssueSessionMode, ServerMsg, SystemStats};

use crate::actions::arg;
use crate::context::short_id;
use crate::gate::Tier;
use crate::hosts::{HostPool, is_running};
use crate::projects::Place;
use crate::snapshot::session_name;
use crate::tools::{ToolSpec, pct};

pub const LIST_ISSUES: &str = "list_issues";
pub const START_ISSUE_WORK: &str = "start_issue_work";

/// How long each host gets to send a load sample when picking one.
pub const SAMPLE_WAIT: Duration = Duration::from_secs(5);
/// Most issues listed.
pub const MAX_ISSUES: usize = 40;

/// CPU over this (basis points: 8500 = 85%) is busy.
pub const BUSY_CPU_BP: u32 = 8_500;
/// Memory over this share is busy.
pub const BUSY_MEM: f64 = 0.90;
/// This many running sessions is a full house.
pub const FULL_SESSIONS: usize = 6;

/// How much room a host has: its last load sample (none: unknown) and
/// the sessions running there.
#[derive(Debug, Clone, PartialEq)]
pub struct Room {
    pub key: String,
    pub label: String,
    /// CPU in basis points (10 000 = every core flat out).
    pub cpu_bp: Option<u32>,
    pub mem_used: u64,
    pub mem_total: u64,
    pub running: usize,
}

impl Room {
    /// The room of a host from `stats` (`None`: no sample came).
    pub fn of(key: &str, label: &str, stats: Option<&SystemStats>, running: usize) -> Self {
        Self {
            key: key.to_string(),
            label: label.to_string(),
            cpu_bp: stats.map(|s| s.host.cpu_bp),
            mem_used: stats.map_or(0, |s| s.host.mem_used),
            mem_total: stats.map_or(0, |s| s.host.mem_total),
            running,
        }
    }

    fn mem_share(&self) -> Option<f64> {
        (self.mem_total > 0).then_some(self.mem_used as f64 / self.mem_total as f64)
    }

    /// Why it's busy (the CPU, the memory, or a full house), if it is.
    pub fn busy(&self) -> Option<String> {
        if let Some(c) = self.cpu_bp
            && c >= BUSY_CPU_BP
        {
            return Some(format!("CPU {}", pct(c)));
        }
        if let Some(m) = self.mem_share()
            && m >= BUSY_MEM
        {
            return Some(format!("memory {:.0}%", m * 100.0));
        }
        if self.running >= FULL_SESSIONS {
            return Some(format!("{} sessions running", self.running));
        }
        None
    }

    /// How loaded it is, 0 (idle) to about 1 (flat out): CPU and memory
    /// (unknown counts as half) and the sessions running.
    pub fn load(&self) -> f64 {
        let cpu = self
            .cpu_bp
            .map_or(0.5, |c| f64::from(c.min(10_000)) / 10_000.0);
        let mem = self.mem_share().unwrap_or(0.5);
        let sessions = (self.running as f64 / FULL_SESSIONS as f64).min(1.0);
        0.4 * cpu + 0.3 * mem + 0.3 * sessions
    }

    /// "CPU 12%, memory 40%, 1 session running".
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        match self.cpu_bp {
            Some(c) => parts.push(format!("CPU {}", pct(c))),
            None => parts.push("no load sample".to_string()),
        }
        if let Some(m) = self.mem_share() {
            parts.push(format!("memory {:.0}%", m * 100.0));
        }
        parts.push(match self.running {
            0 => "nothing running".to_string(),
            1 => "1 session running".to_string(),
            n => format!("{n} sessions running"),
        });
        parts.join(", ")
    }
}

/// The host picked, and why (in words for the user).
#[derive(Debug, Clone, PartialEq)]
pub struct Pick {
    pub key: String,
    pub label: String,
    pub why: String,
}

/// The host with the most room among `rooms` (the hosts that have the
/// project): one that isn't busy over one that is, then the lowest
/// [`Room::load`], then the fewest sessions running, then the first.
pub fn pick_host(rooms: &[Room]) -> Option<Pick> {
    let best = rooms.iter().enumerate().min_by(|(ia, a), (ib, b)| {
        a.busy()
            .is_some()
            .cmp(&b.busy().is_some())
            .then(a.load().total_cmp(&b.load()))
            .then(a.running.cmp(&b.running))
            .then(ia.cmp(ib))
    })?;
    let (_, p) = best;
    let why = if rooms.len() == 1 {
        format!("{} is the only host with it ({})", p.label, p.describe())
    } else {
        let mut why = match p.busy() {
            Some(_) => format!("{} is the least busy ({})", p.label, p.describe()),
            None => format!("{} has room ({})", p.label, p.describe()),
        };
        for o in rooms.iter().filter(|o| o.key != p.key) {
            let what = if o.busy().is_some() {
                "is busy"
            } else {
                "has less"
            };
            why.push_str(&format!("; {} {what} ({})", o.label, o.describe()));
        }
        why
    };
    Some(Pick {
        key: p.key.clone(),
        label: p.label.clone(),
        why,
    })
}

pub fn specs() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: LIST_ISSUES,
            description: "A project's open GitHub issues, as the GUI's Issues tab shows them: number, \
                          title, labels, epics and their children, what blocks what, and which already \
                          have a session.",
            schema: json!({
                "type": "object",
                "properties": {
                    "project": {"type": "string", "description": "The project's name or id."},
                    "refresh": {"type": "boolean", "description": "Fetch from GitHub first (else the cached list)."}
                },
                "required": ["project"],
                "additionalProperties": false
            }),
            read_only: true,
        },
        ToolSpec {
            name: START_ISSUE_WORK,
            description: "Start work on issues of a project: a session per issue, linked to it (its \
                          merge closes it); an epic gets one Epic coordinator session that builds its \
                          children. Leave the host out: the one with the most room (CPU, memory, \
                          sessions running) among those that have the project is picked, and the \
                          result says which and why: tell the user. One issue starts at once; several \
                          at once are risky: they run when the user asked for them (\"start all the open issues\"), else held for their yes (see confirm).",
            schema: json!({
                "type": "object",
                "properties": {
                    "project": {"type": "string", "description": "The project's name or id."},
                    "issues": {"type": "array", "items": {"type": "integer"}, "description": "Issue numbers (from list_issues)."},
                    "mode": {"type": "string", "enum": ["auto", "single", "epic", "per_child"], "description": "auto (default): an epic gets an Epic coordinator, others one session; single: one plain session; per_child: one session per open child of the epic."},
                    "host": {"type": "string", "description": "Only when the user named a host."}
                },
                "required": ["project", "issues"],
                "additionalProperties": false
            }),
            read_only: false,
        },
    ]
}

pub fn is_dispatch_action(name: &str) -> bool {
    name == START_ISSUE_WORK
}

pub fn is_dispatch_tool(name: &str) -> bool {
    name == LIST_ISSUES
}

/// The issue numbers in `args["issues"]` (numbers, or "#12" strings).
pub fn issues_arg(args: &Value) -> Vec<u64> {
    let mut out = Vec::new();
    let mut push = |n: u64| {
        if !out.contains(&n) {
            out.push(n);
        }
    };
    match args.get("issues") {
        Some(Value::Array(a)) => {
            for v in a {
                match v {
                    Value::Number(n) => {
                        if let Some(n) = n.as_u64() {
                            push(n);
                        }
                    }
                    Value::String(s) => {
                        if let Ok(n) = s.trim().trim_start_matches('#').parse() {
                            push(n);
                        }
                    }
                    _ => {}
                }
            }
        }
        Some(Value::Number(n)) => {
            if let Some(n) = n.as_u64() {
                push(n);
            }
        }
        _ => {}
    }
    out
}

fn mode_arg(args: &Value) -> Result<Option<IssueSessionMode>, String> {
    match arg(args, "mode").unwrap_or("auto") {
        "auto" => Ok(None),
        "single" => Ok(Some(IssueSessionMode::Single)),
        "epic" => Ok(Some(IssueSessionMode::Epic)),
        "per_child" => Ok(Some(IssueSessionMode::PerChild)),
        other => Err(format!(
            "mode {other:?}? One of auto, single, epic, per_child."
        )),
    }
}

/// How risky `start_issue_work(args)` is: one session is everyday; a
/// batch (several issues, or one session per child) is risky.
pub fn classify(name: &str, args: &Value) -> (Tier, Option<String>) {
    if name != START_ISSUE_WORK {
        return (Tier::Everyday, None);
    }
    let n = issues_arg(args).len();
    if n > 1 {
        return (Tier::Risky, Some(format!("it starts {n} sessions at once")));
    }
    if matches!(mode_arg(args), Ok(Some(IssueSessionMode::PerChild))) {
        return (
            Tier::Risky,
            Some("it starts a session per child of the epic at once".into()),
        );
    }
    (Tier::Everyday, None)
}

/// The mode an issue starts in: `asked`, else an Epic coordinator for an
/// epic (open children), else one session.
fn mode_for(issue: Option<&IssueInfo>, asked: Option<IssueSessionMode>) -> IssueSessionMode {
    asked.unwrap_or(match issue {
        Some(i) if !i.children.is_empty() => IssueSessionMode::Epic,
        _ => IssueSessionMode::Single,
    })
}

fn mode_words(m: &IssueSessionMode) -> &'static str {
    match m {
        IssueSessionMode::Single => "one session",
        IssueSessionMode::Epic => "an Epic coordinator session",
        IssueSessionMode::PerChild => "a session per child",
    }
}

/// The connected places of `project` (on `host` when named), else why
/// not.
async fn places_of(
    pool: &HostPool,
    project: &str,
    host: Option<&str>,
) -> Result<Vec<Place>, String> {
    let up = |v: Vec<Place>| -> Vec<Place> {
        v.into_iter()
            .filter(|p| p.slot.client().is_some())
            .collect()
    };
    let mut found = up(crate::projects::places(pool, project, host)?);
    if found.is_empty() {
        for slot in pool.find(host)? {
            pool.refresh(&slot).await;
        }
        found = up(crate::projects::places(pool, project, host)?);
    }
    if found.is_empty() {
        // resolve's own words (no such project, its host is down...).
        crate::projects::resolve(pool, project, host).await?;
        return Err(format!("{project:?} isn't on a connected host."));
    }
    // One project per host: the exact name when a host has several that
    // contain it.
    let q = project.trim().to_lowercase();
    let mut out: Vec<Place> = Vec::new();
    for p in found {
        match out.iter().position(|o| o.slot.spec.key == p.slot.spec.key) {
            Some(i) => {
                let exact = |x: &Place| x.project.name.to_lowercase() == q || x.project.id == q;
                if exact(&p) && !exact(&out[i]) {
                    out[i] = p;
                }
            }
            None => out.push(p),
        }
    }
    Ok(out)
}

/// The room of each place's host (sampled side by side).
pub async fn rooms(places: &[Place]) -> Vec<Room> {
    let mut set = tokio::task::JoinSet::new();
    for (i, p) in places.iter().enumerate() {
        let slot = Arc::clone(&p.slot);
        set.spawn(async move {
            let stats = crate::tools::sample(&slot, SAMPLE_WAIT)
                .await
                .ok()
                .flatten();
            let running = slot
                .lock()
                .sessions
                .values()
                .filter(|s| is_running(s))
                .count();
            (
                i,
                Room::of(&slot.spec.key, &slot.label(), stats.as_ref(), running),
            )
        });
    }
    let mut out: Vec<(usize, Room)> = Vec::new();
    while let Some(r) = set.join_next().await {
        if let Ok(r) = r {
            out.push(r);
        }
    }
    out.sort_by_key(|(i, _)| *i);
    out.into_iter().map(|(_, r)| r).collect()
}

/// Where to start: the host the user named, else [`pick_host`].
async fn choose(
    pool: &HostPool,
    project: &str,
    host: Option<&str>,
) -> Result<(Place, String), String> {
    let mut places = places_of(pool, project, host).await?;
    if host.is_some() && places.len() == 1 {
        let p = places.remove(0);
        let why = format!("{} as asked", p.slot.label());
        return Ok((p, why));
    }
    let rooms = rooms(&places).await;
    let pick = pick_host(&rooms).ok_or("No host to start it on.")?;
    let i = places
        .iter()
        .position(|p| p.slot.spec.key == pick.key)
        .ok_or("The picked host went away.")?;
    Ok((places.remove(i), pick.why))
}

async fn issue_list(place: &Place, refresh: bool) -> Result<IssueList, String> {
    match place
        .slot
        .request(ClientMsg::ListIssues {
            project_id: place.project.id.clone(),
            refresh,
        })
        .await?
    {
        ServerMsg::Issues(l) => Ok(*l),
        other => Err(format!("unexpected reply: {other:?}")),
    }
}

/// An issue in a line.
fn issue_line(i: &IssueInfo, all: &[IssueInfo]) -> String {
    let mut line = format!("- #{} {:?}", i.number, i.title);
    if !i.children.is_empty() {
        let open = i
            .children
            .iter()
            .filter(|n| all.iter().any(|c| c.number == **n && c.open))
            .count();
        line.push_str(&format!(
            " (epic: {} children, {open} open)",
            i.children.len()
        ));
    }
    if let Some(p) = i.parent {
        line.push_str(&format!(" (part of #{p})"));
    }
    if !i.labels.is_empty() {
        line.push_str(&format!(" [{}]", i.labels.join(", ")));
    }
    if !i.blocked_by.is_empty() {
        let list: Vec<String> = i.blocked_by.iter().map(|n| format!("#{n}")).collect();
        line.push_str(&format!(" (blocked by {})", list.join(", ")));
    }
    if !i.sessions.is_empty() {
        line.push_str(&format!(" ({} session(s) on it already)", i.sessions.len()));
    }
    line
}

/// `list_issues`'s text.
pub fn issues_text(project: &str, l: &IssueList) -> String {
    let open: Vec<&IssueInfo> = l.issues.iter().filter(|i| i.open).collect();
    let mut out = String::new();
    if let Some(u) = &l.unavailable {
        out.push_str(&format!(
            "(GitHub isn't available here: {u}; this is the cached list.)\n"
        ));
    }
    if let Some(e) = &l.error {
        out.push_str(&format!(
            "(The last refresh failed: {e}; this is the cached list.)\n"
        ));
    }
    if open.is_empty() {
        out.push_str(&format!("No open issues in {project}.\n"));
        return out;
    }
    out.push_str(&format!("{} open issue(s) in {project}:\n", open.len()));
    for i in open.iter().take(MAX_ISSUES) {
        out.push_str(&issue_line(i, &l.issues));
        out.push('\n');
    }
    if open.len() > MAX_ISSUES {
        out.push_str(&format!("- … and {} more\n", open.len() - MAX_ISSUES));
    }
    out
}

/// A batch made exact (the project's id, the host picked now, the
/// issues), and what to read back.
pub async fn prepare(
    pool: &Arc<HostPool>,
    name: &str,
    args: &Value,
) -> Result<(Value, String), String> {
    if name != START_ISSUE_WORK {
        return Err(format!("{name} isn't risky."));
    }
    let project = arg(args, "project").ok_or("project is required.")?;
    let numbers = issues_arg(args);
    let asked = mode_arg(args)?;
    let (place, why) = choose(pool, project, arg(args, "host")).await?;
    let list = issue_list(&place, false).await.ok();
    let lines: Vec<String> = numbers
        .iter()
        .map(|n| {
            let issue = list
                .as_ref()
                .and_then(|l| l.issues.iter().find(|i| i.number == *n));
            let mode = mode_for(issue, asked);
            match issue {
                Some(i) => format!("#{n} {:?} ({})", i.title, mode_words(&mode)),
                None => format!("#{n} ({})", mode_words(&mode)),
            }
        })
        .collect();
    let exact = json!({
        "project": place.project.id,
        "host": place.slot.spec.key,
        "issues": numbers,
        "mode": arg(args, "mode").unwrap_or("auto"),
    });
    Ok((
        exact,
        format!(
            "Start work on {} issue(s) in {} on {} ({why}): {}",
            numbers.len(),
            place.project.name,
            place.slot.label(),
            lines.join(", ")
        ),
    ))
}

/// Run `list_issues` or `start_issue_work` (already through the gate).
pub async fn run(pool: &Arc<HostPool>, name: &str, args: &Value) -> Result<String, String> {
    match name {
        LIST_ISSUES => {
            let project = arg(args, "project").ok_or("project is required.")?;
            let places = places_of(pool, project, arg(args, "host")).await?;
            let place = &places[0];
            let refresh = args.get("refresh").and_then(Value::as_bool) == Some(true);
            let l = issue_list(place, refresh).await?;
            Ok(issues_text(&place.project.name, &l))
        }
        START_ISSUE_WORK => {
            let project = arg(args, "project").ok_or("project is required.")?;
            let numbers = issues_arg(args);
            if numbers.is_empty() {
                return Err("issues is required: the issue numbers (list_issues has them).".into());
            }
            let asked = mode_arg(args)?;
            let (place, why) = choose(pool, project, arg(args, "host")).await?;
            let list = issue_list(&place, false).await.ok();
            let mut lines = Vec::new();
            let mut started = 0;
            for n in &numbers {
                let issue = list
                    .as_ref()
                    .and_then(|l| l.issues.iter().find(|i| i.number == *n));
                let mode = mode_for(issue, asked);
                let title = issue.map(|i| format!(" {:?}", i.title)).unwrap_or_default();
                match place
                    .slot
                    .request(ClientMsg::StartIssueSession {
                        project_id: place.project.id.clone(),
                        issue_number: *n,
                        mode,
                        chat: true,
                    })
                    .await
                {
                    Ok(ServerMsg::Sessions(list)) if !list.is_empty() => {
                        started += list.len();
                        let names: Vec<String> = list
                            .iter()
                            .map(|s| format!("\"{}\" (id {})", session_name(s), short_id(&s.id)))
                            .collect();
                        // The first one started is shown (an Epic: its
                        // coordinator, on its Plan tab).
                        crate::actions::follow_session(
                            pool.hub(),
                            &place.slot,
                            &list[0],
                            matches!(mode, IssueSessionMode::Epic),
                        );
                        {
                            let mut st = place.slot.lock();
                            for s in list {
                                st.sessions.insert(s.id.clone(), s);
                            }
                        }
                        lines.push(format!(
                            "- #{n}{title}: started {} ({})",
                            names.join(", "),
                            mode_words(&mode)
                        ));
                    }
                    Ok(other) => lines.push(format!("- #{n}{title}: didn't start ({other:?})")),
                    Err(e) => lines.push(format!("- #{n}{title}: didn't start: {e}")),
                }
            }
            let text = format!(
                "On {} in {}, because {why}:\n{}",
                place.slot.label(),
                place.project.name,
                lines.join("\n")
            );
            if started == 0 { Err(text) } else { Ok(text) }
        }
        other => Err(format!("unknown tool {other:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn room(key: &str, cpu: Option<u32>, mem: (u64, u64), running: usize) -> Room {
        Room {
            key: key.into(),
            label: key.into(),
            cpu_bp: cpu,
            mem_used: mem.0,
            mem_total: mem.1,
            running,
        }
    }

    #[test]
    fn the_host_with_room_is_picked_and_the_why_says_so() {
        // The server idles, the PC games: the server.
        let p = pick_host(&[
            room("the PC", Some(9_200), (30, 32), 1),
            room("the server", Some(1_200), (40, 100), 1),
        ])
        .unwrap();
        assert_eq!(p.key, "the server");
        assert_eq!(
            p.why,
            "the server has room (CPU 12%, memory 40%, 1 session running); the PC is busy (CPU 92%, memory 94%, 1 session running)"
        );
        // Both fine: the one with fewer sessions (same load otherwise).
        let p = pick_host(&[
            room("a", Some(2_000), (50, 100), 4),
            room("b", Some(2_000), (50, 100), 1),
        ])
        .unwrap();
        assert_eq!(p.key, "b");
        assert!(
            p.why
                .contains("; a has less (CPU 20%, memory 50%, 4 sessions running)"),
            "{}",
            p.why
        );
        // Both busy: the least busy, and it says so.
        let p = pick_host(&[
            room("a", Some(9_900), (95, 100), 2),
            room("b", Some(9_000), (50, 100), 2),
        ])
        .unwrap();
        assert_eq!(p.key, "b");
        assert!(
            p.why.starts_with("b is the least busy (CPU 90%"),
            "{}",
            p.why
        );
        // A full house is busy even when the CPU idles.
        let p = pick_host(&[
            room("a", Some(500), (10, 100), FULL_SESSIONS),
            room("b", Some(3_000), (60, 100), 2),
        ])
        .unwrap();
        assert_eq!(p.key, "b");
        assert!(
            p.why
                .contains("a is busy (CPU 5%, memory 10%, 6 sessions running)"),
            "{}",
            p.why
        );
        // No sample: counted as half loaded, said so.
        let p = pick_host(&[
            room("a", None, (0, 0), 0),
            room("b", Some(9_000), (10, 100), 0),
        ])
        .unwrap();
        assert_eq!(p.key, "a");
        assert!(
            p.why
                .starts_with("a has room (no load sample, nothing running)"),
            "{}",
            p.why
        );
        // One host: it's the only one.
        let p = pick_host(&[room("solo", Some(100), (1, 10), 0)]).unwrap();
        assert!(
            p.why.starts_with("solo is the only host with it"),
            "{}",
            p.why
        );
        assert_eq!(pick_host(&[]), None);
    }

    #[test]
    fn one_issue_is_everyday_a_batch_is_risky() {
        let t = |a: Value| classify(START_ISSUE_WORK, &a).0;
        assert_eq!(t(json!({"issues": [12]})), Tier::Everyday);
        assert_eq!(t(json!({"issues": [12], "mode": "epic"})), Tier::Everyday);
        assert_eq!(t(json!({"issues": [12, 13]})), Tier::Risky);
        assert_eq!(t(json!({"issues": ["#12", "13"]})), Tier::Risky);
        assert_eq!(t(json!({"issues": [12, 12]})), Tier::Everyday);
        assert_eq!(t(json!({"issues": [12], "mode": "per_child"})), Tier::Risky);
        assert_eq!(issues_arg(&json!({"issues": ["#7", 8, "x"]})), [7, 8]);
        assert!(is_dispatch_action(START_ISSUE_WORK) && is_dispatch_tool(LIST_ISSUES));
    }
}
