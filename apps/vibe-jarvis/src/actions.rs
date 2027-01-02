//! Jarvis's hands: the write tools (start, stop and end sessions, answer
//! their prompts, merge, discard a branch), sending the same client
//! messages the GUI sends, behind the safety tiers of [`crate::gate`]:
//! [`call`] runs everyday actions at once, and risky ones at once only when
//! the user's own words asked for them ([`crate::authorize`]); else it
//! holds them for a confirm question and the user's yes (`confirm`). Every
//! action, its tier, who authorized it or why it was asked goes in the
//! debug log.

use std::path::Path;
use std::sync::Arc;

use serde_json::{Value, json};
use vibe_client::jarvis::{DebugKind, OpenProject};
use vibe_proto::{ClientMsg, ContentBlock, MergeStrategy, ServerMsg, SessionInfo, ViewMode};

use crate::context::short_id;
use crate::gate::{Gate, Tier, risky_text};
use crate::hosts::{HostPool, Slot, is_running};
use crate::hub::Hub;
use crate::snapshot::{PermissionAsk, session_name, status_text};
use crate::tools::ToolSpec;

pub const START_SESSION: &str = "start_session";
pub const STOP_SESSION: &str = "stop_session";
pub const ANSWER_PROMPT: &str = "answer_prompt";
pub const END_SESSION: &str = "end_session";
pub const DISCARD_BRANCH: &str = "discard_branch";
pub const MERGE: &str = "merge";
pub const CONFIRM: &str = "confirm";
pub const OPEN_GUI: &str = "open_gui";

fn session_arg() -> Value {
    json!({"type": "string", "description": "Session id (or its first 8 characters) or title."})
}

/// The write tools, in the order Claude sees them (after the read-only
/// ones).
pub fn specs() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: START_SESSION,
            description: "Start a new coding session (a Claude Code agent on its own branch) in a \
                          project, optionally with its first prompt. Give the host when the project \
                          is on several.",
            schema: json!({
                "type": "object",
                "properties": {
                    "project": {"type": "string", "description": "The project's name or id."},
                    "host": {"type": "string", "description": "A host's name or key. Needed when the project is on several hosts."},
                    "prompt": {"type": "string", "description": "What the session should do (its first message)."}
                },
                "required": ["project"],
                "additionalProperties": false
            }),
            read_only: false,
        },
        ToolSpec {
            name: STOP_SESSION,
            description: "Stop a session's agent (kill it); the session, its branch and its work stay.",
            schema: json!({
                "type": "object",
                "properties": {"session": session_arg()},
                "required": ["session"],
                "additionalProperties": false
            }),
            read_only: false,
        },
        ToolSpec {
            name: ANSWER_PROMPT,
            description: "Answer a session waiting for input: a permission prompt (answer yes or no), \
                          or the agent's question (the answer is sent as the user's message).",
            schema: json!({
                "type": "object",
                "properties": {
                    "session": session_arg(),
                    "answer": {"type": "string", "description": "The answer, in the user's words."}
                },
                "required": ["session", "answer"],
                "additionalProperties": false
            }),
            read_only: false,
        },
        ToolSpec {
            name: END_SESSION,
            description: "End a session: its agent stops and its worktree is removed; its branch \
                          is kept (with any unmerged commits). Risky: runs when the user asked for it, else held for their yes (see confirm).",
            schema: json!({
                "type": "object",
                "properties": {"session": session_arg()},
                "required": ["session"],
                "additionalProperties": false
            }),
            read_only: false,
        },
        ToolSpec {
            name: DISCARD_BRANCH,
            description: "End a session and delete its branch: its unmerged work is thrown away. Risky: runs when the user asked for it, else held for their yes (see confirm).",
            schema: json!({
                "type": "object",
                "properties": {"session": session_arg()},
                "required": ["session"],
                "additionalProperties": false
            }),
            read_only: false,
        },
        ToolSpec {
            name: MERGE,
            description: "Merge a session's branch into its base branch (locally), or push it and \
                          open a pull request. Risky: runs when the user asked for it, else held for their yes (see confirm).",
            schema: json!({
                "type": "object",
                "properties": {
                    "session": session_arg(),
                    "pull_request": {"type": "boolean", "description": "Open a pull request instead of merging locally."}
                },
                "required": ["session"],
                "additionalProperties": false
            }),
            read_only: false,
        },
        ToolSpec {
            name: OPEN_GUI,
            description: "Open Vibe IDE (the GUI) on a project, on the host it's on: \"open vibe-ide\", \
                          \"work on AOS-Godot\". A running Vibe IDE switches to it; else one starts. \
                          Optionally shows a session, or starts a new one with a prompt.",
            schema: json!({
                "type": "object",
                "properties": {
                    "project": {"type": "string", "description": "The project's name or id."},
                    "host": {"type": "string", "description": "A host's name or key. Needed when the project is on several hosts."},
                    "session": {"type": "string", "description": "Show this session (id or title)."},
                    "start_session": {"type": "boolean", "description": "Start a new session in it."},
                    "prompt": {"type": "string", "description": "The new session's first prompt (with start_session)."}
                },
                "required": ["project"],
                "additionalProperties": false
            }),
            read_only: false,
        },
        ToolSpec {
            name: CONFIRM,
            description: "Run a risky action the app held because the user hadn't asked for it, by \
                          its confirmation id, once you asked them and their answer is a yes \
                          (\"yeah\", \"go ahead\", \"do it\"). Anything else is refused, and so is \
                          calling it before they answered.",
            schema: json!({
                "type": "object",
                "properties": {"id": {"type": "string", "description": "The confirmation id the risky tool returned (like c1)."}},
                "required": ["id"],
                "additionalProperties": false
            }),
            read_only: false,
        },
    ]
}

/// Is `name` one of the write tools?
pub fn is_action(name: &str) -> bool {
    specs().iter().any(|t| t.name == name)
        || name == crate::desktop::WINDOW
        || crate::computer::is_input(name)
        || crate::plan::is_plan_action(name)
        || crate::dispatch::is_dispatch_action(name)
        || crate::runs::is_run_action(name)
}

/// Whether calling `name` with `args` may end in a confirm question held
/// for the user's yes (a risky write tool; `confirm` runs a held one, it holds none).
pub fn may_hold(pool: &HostPool, name: &str, args: &Value) -> bool {
    is_action(name) && name != CONFIRM && classify(pool, name, &without_pins(args)).0 == Tier::Risky
}

/// A string argument, trimmed, not empty.
pub fn arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

/// The one session `q` names on the connected hosts, else why not.
pub fn one_session(pool: &HostPool, q: &str) -> Result<(Arc<Slot>, SessionInfo), String> {
    let found = crate::tools::find_sessions(pool, q);
    match found.as_slice() {
        [] => Err(format!(
            "No session matches {q:?} on the connected hosts (session_status lists them)."
        )),
        [one] => Ok(one.clone()),
        many => {
            let list: Vec<String> = many
                .iter()
                .take(8)
                .map(|(h, s)| {
                    format!(
                        "\"{}\" on {} (id {})",
                        session_name(s),
                        h.label(),
                        short_id(&s.id)
                    )
                })
                .collect();
            Err(format!(
                "Which one? {} sessions match {q:?}: {}. Ask the user, then call again with the id.",
                many.len(),
                list.join("; ")
            ))
        }
    }
}

/// How a session is named in a sentence.
pub fn describe(slot: &Slot, s: &SessionInfo) -> String {
    let project = slot
        .lock()
        .projects
        .iter()
        .find(|p| p.id == s.project_id)
        .map_or_else(|| s.project_id.clone(), |p| p.name.clone());
    format!(
        "\"{}\" ({project} on {}, id {})",
        session_name(s),
        slot.label(),
        short_id(&s.id)
    )
}

/// The permission prompt waiting in session `id` (the oldest).
pub fn waiting_permission(slot: &Slot, id: &str) -> Option<PermissionAsk> {
    slot.lock()
        .permissions
        .values()
        .find(|p| p.session_id == id)
        .cloned()
}

/// `text`'s words, lowercase, without punctuation (apostrophes dropped:
/// "don't" is "dont").
pub fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .replace(['\'', '\u{2019}'], "")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// `answer` as a yes or no (to a permission prompt), if it is one: the
/// same yes and no as the Fable offer's ([`crate::escalate::is_yes`] /
/// [`crate::escalate::is_no`]), plus "allow" / "approve" and "deny" /
/// "reject", a permission prompt's own words.
pub fn yes_or_no(answer: &str) -> Option<bool> {
    let first = words(answer).into_iter().next().unwrap_or_default();
    if crate::escalate::is_no(answer) || matches!(first.as_str(), "deny" | "reject" | "block") {
        Some(false)
    } else if crate::escalate::is_yes(answer) || matches!(first.as_str(), "allow" | "approve") {
        Some(true)
    } else {
        None
    }
}

/// [`classify`] with the app's state: a computer-use step is weighed with
/// the text typed and not yet sent ([`crate::computer::classify_with`]:
/// an Enter or a click then may send it, whatever the intent says).
pub fn classify_in(hands: &Hands<'_>, name: &str, args: &Value) -> (Tier, Option<String>) {
    if crate::computer::is_input(name) {
        return crate::computer::classify_with(
            name,
            args,
            &hands.computer.typed(),
            &hands.computer.shot_exe(),
        );
    }
    classify(hands.pool, name, args)
}

/// How risky write tool `name(args)` is, and why when risky.
pub fn classify(pool: &HostPool, name: &str, args: &Value) -> (Tier, Option<String>) {
    let risky = |why: &str| (Tier::Risky, Some(why.to_string()));
    match name {
        n if crate::plan::is_plan_action(n) => crate::plan::classify(n, args),
        n if crate::dispatch::is_dispatch_action(n) => crate::dispatch::classify(n, args),
        n if crate::computer::is_input(n) => crate::computer::classify(n, args),
        END_SESSION => risky("it ends the session"),
        DISCARD_BRANCH => risky("it deletes the branch and its unmerged work"),
        MERGE => risky("it merges into the base branch"),
        OPEN_GUI if args.get("start_session").and_then(Value::as_bool) != Some(true) => {
            (Tier::Everyday, None)
        }
        START_SESSION | OPEN_GUI => match arg(args, "prompt").and_then(risky_text) {
            Some(why) => risky(&format!("the prompt says so: {why}")),
            None => (Tier::Everyday, None),
        },
        ANSWER_PROMPT => {
            let answer = arg(args, "answer").unwrap_or_default();
            if let Some(why) = risky_text(answer) {
                return risky(&format!("the answer says so: {why}"));
            }
            // Allowing a permission prompt that deletes or force-pushes.
            let permission = arg(args, "session")
                .and_then(|q| one_session(pool, q).ok())
                .and_then(|(slot, s)| waiting_permission(&slot, &s.id));
            if let Some(ask) = permission
                && yes_or_no(answer) == Some(true)
                && let Some(why) = risky_text(&format!("{} {}", ask.tool_name, ask.summary))
            {
                return risky(&format!(
                    "it allows {} ({}): {why}",
                    ask.tool_name, ask.summary
                ));
            }
            (Tier::Everyday, None)
        }
        _ => (Tier::Everyday, None),
    }
}

/// A risky call made exact (the session or project resolved to its id
/// and host, so `confirm` runs what was read back), and its read-back.
pub async fn prepare(
    hands: &Hands<'_>,
    name: &str,
    args: &Value,
    why: &str,
) -> Result<(Value, String), String> {
    let pool = hands.pool;
    if crate::plan::is_plan_action(name) {
        let (exact, text) = crate::plan::prepare(pool, hands.plans, name, args).await?;
        return Ok((exact, format!("{text} (risky: {why})")));
    }
    if crate::dispatch::is_dispatch_action(name) {
        let (exact, text) = crate::dispatch::prepare(pool, name, args).await?;
        return Ok((exact, format!("{text} (risky: {why})")));
    }
    if crate::computer::is_input(name) {
        let (exact, text) = crate::computer::prepare(hands.computer, name, args)?;
        return Ok((exact, format!("{text} (risky: {why})")));
    }
    let mut exact = args.clone();
    let text = match name {
        START_SESSION | OPEN_GUI => {
            let project = arg(args, "project").ok_or("project is required.")?;
            let place = crate::projects::resolve(pool, project, arg(args, "host")).await?;
            exact["project"] = json!(place.project.id);
            exact["host"] = json!(place.slot.spec.key);
            format!(
                "{} a session in {} on {} with the prompt {:?}",
                if name == OPEN_GUI {
                    "Open Vibe IDE and start"
                } else {
                    "Start"
                },
                place.project.name,
                place.slot.label(),
                arg(args, "prompt").unwrap_or_default()
            )
        }
        _ => {
            let (slot, s) = session_of(pool, args)?;
            exact["session"] = json!(s.id);
            let who = describe(&slot, &s);
            let unmerged = match slot
                .request(ClientMsg::UnmergedCommits {
                    session_id: s.id.clone(),
                })
                .await
            {
                Ok(ServerMsg::UnmergedCommits { base, count, .. }) => Some((base, count)),
                _ => None,
            };
            match name {
                END_SESSION => format!(
                    "End {who}: its agent stops and its worktree is removed; branch {} is kept",
                    s.branch
                ),
                DISCARD_BRANCH => match unmerged {
                    Some((_, n)) if n > 0 => format!(
                        "Discard {who}: end it and delete branch {}, throwing away {n} unmerged commit(s)",
                        s.branch
                    ),
                    _ => format!("Discard {who}: end it and delete branch {}", s.branch),
                },
                MERGE if args.get("pull_request").and_then(Value::as_bool) == Some(true) => {
                    format!("Push {who} and open a pull request")
                }
                MERGE => match unmerged {
                    Some((base, n)) => {
                        format!("Merge {who} into {base} ({n} commit(s) plus any uncommitted work)")
                    }
                    None => format!("Merge {who} into its base branch"),
                },
                ANSWER_PROMPT => {
                    let answer = arg(args, "answer").unwrap_or_default();
                    match waiting_permission(&slot, &s.id) {
                        Some(ask) => {
                            exact["request_id"] = json!(ask.request_id);
                            let verb = match yes_or_no(answer) {
                                Some(false) => "Deny",
                                _ => "Allow",
                            };
                            format!("{verb} {} in {who}: {}", ask.tool_name, ask.summary.trim())
                        }
                        None => {
                            exact["as_message"] = json!(true);
                            format!("Answer {who} with {answer:?}")
                        }
                    }
                }
                _ => format!("{name} on {who}"),
            }
        }
    };
    Ok((exact, format!("{text} (risky: {why})")))
}

/// What the write tools act with: the hosts, the gate, the hub, the GUI
/// to start, and the current Plan thread.
pub struct Hands<'a> {
    pub pool: &'a Arc<HostPool>,
    pub gate: &'a Gate,
    pub hub: &'a Hub,
    pub gui: Option<&'a Path>,
    pub plans: &'a crate::plan::PlanDesk,
    /// The PC's windows ([`crate::desktop`]).
    pub windows: &'a Arc<dyn crate::desktop::WindowBackend>,
    /// The gist cards (what each session is called, for the authorizer).
    pub gists: &'a crate::gists::GistStore,
    /// The authorizer's Haiku check ([`crate::authorize`]).
    pub haiku: &'a crate::authorize::Haiku,
    /// Computer use on the PC ([`crate::computer`]).
    pub computer: &'a Arc<crate::computer::Computer>,
    /// The programs run targets launched on the PC ([`crate::runs`]).
    pub runner: &'a Arc<crate::runs::Runner>,
    /// Skip permissions is on: a risky call the user's words didn't
    /// authorize runs anyway (logged), a permanent delete never does
    /// ([`crate::gate::permanent_delete`]).
    pub skip_permissions: bool,
}

/// Write tool `name(args)` from Claude, through the gate: everyday ones
/// run; risky ones run when the user's own words asked for them
/// ([`crate::authorize`]) and are held for a confirm question otherwise;
/// `confirm` runs a held one after the user's yes. All of them refuse
/// unless `user_turn` (the brain is answering the user's own words, see
/// [`crate::brain::Brain::in_user_turn`]).
pub async fn call(
    hands: &Hands<'_>,
    user_turn: bool,
    name: &str,
    args: &Value,
) -> Result<String, String> {
    let Hands { gate, hub, .. } = *hands;
    // Only in a turn the user started (their words in front of the
    // brain): not while it reads a job's result, not from another client.
    if !user_turn {
        let why = format!(
            "Refused: {name} only runs while answering the user's own words (this turn isn't \
             theirs). Nothing was done; tell the user, and let them ask for it."
        );
        hub.debug(
            DebugKind::Action,
            &format!("{name}: refused outside a user turn"),
            &args.to_string(),
        );
        return Err(why);
    }
    if name == CONFIRM {
        let id = arg(args, "id").ok_or("id is required: the confirmation id.")?;
        let held = match gate.confirm(id) {
            Ok(p) => p,
            Err(why) => {
                hub.debug(DebugKind::Action, &format!("confirm {id}: refused"), &why);
                return Err(why);
            }
        };
        hub.debug(
            DebugKind::Action,
            &format!("{} (risky): confirmed with a yes ({id})", held.tool),
            &held.readback,
        );
        let key = action_of(hands, &held.tool, &held.args, &held.readback).key();
        let result = run_with(hands, &held.tool, &held.args, true).await;
        if result.is_err() {
            gate.failed(&key);
        }
        log_result(hub, &held.tool, &result);
        return result;
    }
    // The pins are the gate's, set by `prepare` on what was read back:
    // from Claude they'd aim a plain yes past the risky re-check.
    let args = &without_pins(args);
    let (tier, why) = classify_in(hands, name, args);
    if tier == Tier::Risky {
        let why = why.unwrap_or_default();
        // Skip permissions never covers a permanent delete: refused, not
        // asked (asked for or not).
        if hands.skip_permissions && crate::gate::permanent_delete(&why) {
            hub.debug(
                DebugKind::Action,
                &format!(
                    "{name} (risky): refused: a permanent delete while skip permissions is on"
                ),
                &format!("{why}; {args}"),
            );
            return Err(crate::gate::SKIP_REFUSED.to_string());
        }
        let (exact, readback) = prepare(hands, name, args, &why).await?;
        let action = action_of(hands, name, &exact, &readback);
        let said = gate.said();
        let decision = if hands.skip_permissions {
            // Only the rule (no slow check): whatever it says, it runs.
            match crate::authorize::rule(&said, &action, &live_sessions(hands)) {
                crate::authorize::Rule::Yes(by) => crate::authorize::Decision::Authorized {
                    words: crate::hub::clip(&said.quoted(), 200),
                    how: format!("rule: {by}"),
                },
                crate::authorize::Rule::No(would) | crate::authorize::Rule::Unsure(would) => {
                    log::warn!("{name}: ran only because skip permissions is on: {readback}");
                    crate::authorize::Decision::Authorized {
                        words: crate::hub::clip(&said.quoted(), 200),
                        how: format!("skip permissions is on; without it I'd have asked: {would}"),
                    }
                }
            }
        } else {
            crate::authorize::decide(hands.haiku, &said, &action, &live_sessions(hands)).await
        };
        match decision {
            crate::authorize::Decision::Authorized { words, how } => {
                hub.debug(
                    DebugKind::Action,
                    &format!("{name} (risky): authorized by: '{words}' ({how})"),
                    &readback,
                );
                let result = run_with(hands, name, &exact, true).await;
                if result.is_err() {
                    gate.failed(&action.key());
                }
                log_result(hub, name, &result);
                return result;
            }
            crate::authorize::Decision::Ask(asked) => {
                let id = gate.hold(name, exact, &readback);
                hub.debug(
                    DebugKind::Action,
                    &format!("{name} (risky): asked: {asked} ({id})"),
                    &readback,
                );
                return Ok(format!(
                    "NOT DONE YET: the user didn't ask for this ({asked}). Ask them in one short \
                     question whether to do it: \"{readback}\". Only when their next words are a \
                     yes (\"yeah\", \"go ahead\", \"do it\"), call confirm with id \"{id}\"; \
                     anything else and it doesn't happen."
                ));
            }
        }
    }
    hub.debug(
        DebugKind::Action,
        &format!("{name} ({}): running", tier.label()),
        &args.to_string(),
    );
    let result = run_with(hands, name, args, false).await;
    log_result(hub, name, &result);
    result
}

/// The keys only a confirmed read-back may carry ([`prepare`] sets them
/// on the held call): `request_id` pins `answer_prompt` to the permission
/// prompt that was read back, `as_message` sends it as a message.
pub const PIN_KEYS: [&str; 2] = ["request_id", "as_message"];

/// `args` without [`PIN_KEYS`]: what Claude's own call may say.
pub fn without_pins(args: &Value) -> Value {
    let mut args = args.clone();
    if let Some(map) = args.as_object_mut() {
        for k in PIN_KEYS {
            map.remove(k);
        }
    }
    args
}

/// What session `s` on `slot` is called, for the authorizer: its title,
/// branch, project, id, issues and its gist card's title and keywords.
pub fn session_names(hands: &Hands<'_>, slot: &Slot, s: &SessionInfo) -> Vec<String> {
    let project = slot
        .lock()
        .projects
        .iter()
        .find(|p| p.id == s.project_id)
        .map(|p| p.name.clone())
        .unwrap_or_default();
    let card = hands.gists.get(&slot.spec.key, &s.id);
    let mut texts: Vec<String> = vec![
        session_name(s),
        s.title.clone().unwrap_or_default(),
        s.branch.clone(),
        project,
        s.id.clone(),
    ];
    texts.extend(s.issues.iter().map(u64::to_string));
    if let Some(c) = card {
        texts.push(c.title.clone());
        texts.extend(c.keywords.iter().cloned());
    }
    let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
    crate::authorize::names_of(&refs)
}

/// Every session on the connected hosts, by its key and names (the
/// authorizer tells a named target from another one called the same).
pub fn live_sessions(hands: &Hands<'_>) -> Vec<(String, Vec<String>)> {
    let mut out = Vec::new();
    for slot in hands.pool.hosts() {
        let sessions: Vec<SessionInfo> = slot.lock().sessions.values().cloned().collect();
        for s in sessions {
            out.push((
                crate::authorize::session_key(&slot.spec.key, &s.id),
                session_names(hands, &slot, &s),
            ));
        }
    }
    out
}

/// The risk in a risky prompt or answer ([`risky_text`]) and the risky
/// words themselves, from the exact call (a pinned permission prompt's
/// own words too).
fn risk_of(pool: &HostPool, name: &str, exact: &Value) -> (&'static str, String) {
    let of = |t: &str| risky_text(t).map(|why| (why, t.to_string()));
    let found = match name {
        START_SESSION | OPEN_GUI => arg(exact, "prompt").and_then(of),
        _ => arg(exact, "answer").and_then(of).or_else(|| {
            let (slot, s) = session_of(pool, exact).ok()?;
            let ask = match arg(exact, "request_id") {
                Some(rid) => slot.lock().permissions.get(rid).cloned(),
                None => waiting_permission(&slot, &s.id),
            }?;
            risky_text(&format!("{} {}", ask.tool_name, ask.summary))
                .map(|why| (why, ask.summary.clone()))
        }),
    };
    found.unwrap_or(("it is risky", String::new()))
}

/// Risky call `name(exact)` (made exact by [`prepare`]) as the authorizer
/// weighs it: what kind of action, on what, and its read-back.
pub fn action_of(
    hands: &Hands<'_>,
    name: &str,
    exact: &Value,
    readback: &str,
) -> crate::authorize::Action {
    use crate::authorize::{Family, Target};
    let pool = hands.pool;
    let session_target = || match session_of(pool, exact) {
        Ok((slot, s)) => Target::Session {
            key: crate::authorize::session_key(&slot.spec.key, &s.id),
            names: session_names(hands, &slot, &s),
        },
        Err(_) => Target::Session {
            key: format!("session:?/{}", arg(exact, "session").unwrap_or_default()),
            names: Vec::new(),
        },
    };
    let mut command = String::new();
    let mut risk = || {
        let (why, text) = risk_of(pool, name, exact);
        command = text;
        Family::Risk(why)
    };
    let (family, target) = match name {
        MERGE if exact.get("pull_request").and_then(Value::as_bool) == Some(true) => {
            (Family::PullRequest, session_target())
        }
        MERGE => (Family::Merge, session_target()),
        END_SESSION => (Family::End, session_target()),
        DISCARD_BRANCH => (Family::Discard, session_target()),
        ANSWER_PROMPT => (risk(), session_target()),
        START_SESSION | OPEN_GUI => {
            let host = arg(exact, "host").unwrap_or_default();
            let id = arg(exact, "project").unwrap_or_default();
            let project = pool
                .hosts()
                .into_iter()
                .find(|s| s.spec.key == host)
                .and_then(|s| s.lock().projects.iter().find(|p| p.id == id).cloned())
                .map_or_else(|| id.to_string(), |p| p.name);
            (
                risk(),
                Target::Project {
                    names: crate::authorize::names_of(&[&project]),
                },
            )
        }
        crate::plan::PUBLISH_DRAFTS => {
            let host = arg(exact, "host").unwrap_or_default();
            let thread = arg(exact, "thread").unwrap_or_default();
            let names = pool
                .hosts()
                .into_iter()
                .find(|s| s.spec.key == host)
                .and_then(|s| s.lock().sessions.get(thread).cloned())
                .map(|s| crate::authorize::names_of(&[&session_name(&s)]))
                .unwrap_or_default();
            let current = hands
                .plans
                .current()
                .is_some_and(|c| c.thread_id == thread && c.host == host);
            (
                Family::Publish,
                Target::Thread {
                    key: crate::authorize::thread_key(host, thread),
                    names,
                    current,
                },
            )
        }
        crate::dispatch::START_ISSUE_WORK => (
            Family::StartWork,
            Target::Issues {
                numbers: crate::dispatch::issues_arg(exact),
                per_child: arg(exact, "mode") == Some("per_child"),
            },
        ),
        // Computer use sending a message or a search: the text that goes
        // (all of it, what's typed and not sent yet) and who it goes to.
        n if crate::computer::is_input(n)
            && crate::computer::classify_with(
                n,
                exact,
                &hands.computer.typed(),
                &hands.computer.shot_exe(),
            )
            .1
            .as_deref()
                == Some(crate::computer::SENDS) =>
        {
            let mut text = hands.computer.typed();
            if n == crate::computer::TYPE_TEXT {
                text.push_str(arg(exact, "text").unwrap_or_default());
            }
            // Who gets it, from the app's own state only: the title of the
            // window the screenshot was of (never the brain's intent). A
            // whole-screen or monitor shot names nobody.
            let title = match hands.computer.last_shot().map(|s| s.area) {
                Some(crate::computer::Area::Window { title, .. }) => title,
                _ => String::new(),
            };
            // Not a chat or mail window (a browser on Google, YouTube): a
            // search the user asked for, its words all theirs.
            let family = if crate::computer::is_messaging(&hands.computer.shot_exe(), &title) {
                Family::Send
            } else {
                Family::Search
            };
            (
                family,
                Target::Message {
                    text,
                    to: crate::authorize::names_of(&[&title]),
                },
            )
        }
        // A risky tool no rule knows (another computer-use step): the
        // Haiku check decides, from the user's words and its (escaped)
        // read-back.
        _ => (Family::Other, crate::authorize::Target::None),
    };
    crate::authorize::Action {
        tool: name.to_string(),
        family,
        target,
        readback: readback.to_string(),
        command,
    }
}

/// [`run`] (or, `confirmed`, [`run_confirmed`]), `open_gui` (which needs
/// the GUIs watching and the GUI to start), `window` ([`crate::desktop`]), the Plan tools
/// ([`crate::plan`]), the dispatcher's ([`crate::dispatch`]) and the run
/// tools ([`crate::runs`]).
pub async fn run_with(
    hands: &Hands<'_>,
    name: &str,
    args: &Value,
    confirmed: bool,
) -> Result<String, String> {
    let pool = hands.pool;
    let (result, follow) = crate::follow::scope(async {
        if name == OPEN_GUI {
            open_gui(pool, hands.hub, hands.gui, args).await
        } else if name == crate::desktop::WINDOW {
            crate::desktop::window(Arc::clone(hands.windows), hands.hub, args).await
        } else if crate::computer::is_input(name) {
            let ctx = crate::computer::Ctx {
                computer: hands.computer,
                windows: hands.windows,
                hub: hands.hub,
            };
            crate::computer::run(&ctx, name, args).await
        } else if crate::plan::is_plan_action(name) {
            crate::plan::run(pool, hands.plans, name, args).await
        } else if crate::dispatch::is_dispatch_action(name) {
            crate::dispatch::run(pool, name, args).await
        } else if crate::runs::is_run_action(name) {
            let ctx = crate::runs::Ctx {
                pool,
                runner: hands.runner,
                hub: hands.hub,
            };
            crate::runs::run(&ctx, name, args).await
        } else if confirmed {
            run_confirmed(pool, name, args).await
        } else {
            run(pool, name, args).await
        }
    })
    .await;
    // What it started (offered the moment it existed): the GUIs' answers,
    // and whether it's on the user's screen now.
    match (result, follow) {
        (Ok(mut text), Some(f)) => {
            if let Some(note) = crate::follow::settle(hands.hub, name, f).await {
                text.push(' ');
                text.push_str(&note);
            }
            Ok(text)
        }
        (result, _) => result,
    }
}

/// Offer the GUIs session `s`, just started on `slot`, to show
/// ([`crate::follow`]); `session_plan`: its Plan tab (an Epic's stages).
pub fn follow_session(hub: &Hub, slot: &Slot, s: &SessionInfo, session_plan: bool) {
    let what = format!(
        "{} {}",
        if session_plan {
            "the Epic session"
        } else {
            "the session"
        },
        describe(slot, s)
    );
    crate::follow::offer(
        hub,
        what,
        OpenProject {
            host: slot.spec.key.clone(),
            project: s.project_id.clone(),
            session: Some(s.id.clone()),
            session_plan,
            ..Default::default()
        },
    );
}

/// `open_gui`: a running GUI (one watching the pipe) is asked to switch
/// ([`vibe_client::jarvis::Event::Open`]); else `gui` starts with
/// `--remote HOST --project NAME` (or the host's local / WSL flags).
pub async fn open_gui(
    pool: &Arc<HostPool>,
    hub: &Hub,
    gui: Option<&Path>,
    args: &Value,
) -> Result<String, String> {
    let project = arg(args, "project").ok_or("project is required.")?;
    let place = crate::projects::resolve(pool, project, arg(args, "host")).await?;
    let session = match arg(args, "session") {
        Some(q) => {
            let (slot, s) = one_session(pool, q)?;
            if slot.spec.key != place.slot.spec.key || s.project_id != place.project.id {
                return Err(format!(
                    "{} isn't in {} on {}.",
                    describe(&slot, &s),
                    place.project.name,
                    place.slot.label()
                ));
            }
            Some(s.id)
        }
        None => None,
    };
    let new_session =
        session.is_none() && args.get("start_session").and_then(Value::as_bool) == Some(true);
    let req = OpenProject {
        host: place.slot.spec.key.clone(),
        project: place.project.id.clone(),
        session,
        new_session,
        prompt: arg(args, "prompt")
            .filter(|_| new_session)
            .map(str::to_string),
        ..Default::default()
    };
    let what = format!("{} on {}", place.project.name, place.slot.label());
    let then = if new_session {
        " and started a new session there"
    } else if req.session.is_some() {
        " on that session"
    } else {
        ""
    };
    if hub.open_project(req.clone()) {
        return Ok(format!("Switched Vibe IDE to {what}{then}."));
    }
    let Some(gui) = gui else {
        return Err("I couldn't find Vibe IDE (vibe-gui) next to me to start it.".into());
    };
    let gui_args = vibe_client::jarvis::gui_args(Some(&place.slot.spec.target), &req);
    hub.debug(
        DebugKind::Action,
        "open_gui: starting Vibe IDE",
        &format!("{} {}", gui.display(), gui_args.join(" ")),
    );
    let mut cmd = std::process::Command::new(gui);
    cmd.args(&gui_args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    match cmd.spawn() {
        Ok(mut child) => {
            // Reaped when it exits (no zombie while Jarvis runs).
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            Ok(format!("Opened Vibe IDE on {what}{then}."))
        }
        Err(e) => Err(format!("Couldn't start Vibe IDE ({}): {e}", gui.display())),
    }
}

fn log_result(hub: &Hub, name: &str, result: &Result<String, String>) {
    match result {
        Ok(t) => hub.debug(DebugKind::Action, &format!("{name}: done"), t),
        Err(e) => hub.debug(DebugKind::Action, &format!("{name}: failed"), e),
    }
}

/// Run write tool `name` with `args` (already allowed by the gate as an
/// everyday call): [`PIN_KEYS`] are dropped, so an answer goes to the
/// prompt waiting now, after the risky re-check.
pub async fn run(pool: &Arc<HostPool>, name: &str, args: &Value) -> Result<String, String> {
    run_as(pool, name, &without_pins(args), false).await
}

/// Run a risky call the user asked for or said yes to (the gate's held `args`,
/// pins and all).
pub async fn run_confirmed(
    pool: &Arc<HostPool>,
    name: &str,
    args: &Value,
) -> Result<String, String> {
    run_as(pool, name, args, true).await
}

async fn run_as(
    pool: &Arc<HostPool>,
    name: &str,
    args: &Value,
    confirmed: bool,
) -> Result<String, String> {
    match name {
        START_SESSION => {
            let project = arg(args, "project").ok_or("project is required.")?;
            let place = crate::projects::resolve(pool, project, arg(args, "host")).await?;
            let prompt = arg(args, "prompt").map(str::to_string);
            let reply = place
                .slot
                .request(ClientMsg::CreateSession {
                    project_id: place.project.id.clone(),
                    base: None,
                    agent: None,
                    // Chat: its answers can be read back (read_last_answer).
                    chat: true,
                    prompt,
                })
                .await?;
            let ServerMsg::SessionCreated(info) = reply else {
                return Err(format!("unexpected reply: {reply:?}"));
            };
            place
                .slot
                .lock()
                .sessions
                .insert(info.id.clone(), info.clone());
            follow_session(pool.hub(), &place.slot, &info, false);
            Ok(format!(
                "Started {} on branch {}.",
                describe(&place.slot, &info),
                info.branch
            ))
        }
        STOP_SESSION => {
            let (slot, s) = session_of(pool, args)?;
            if !is_running(&s) {
                return Ok(format!(
                    "{} isn't running ({}): nothing to stop.",
                    describe(&slot, &s),
                    status_text(&s.status)
                ));
            }
            let reply = slot
                .request(ClientMsg::StopSession {
                    session_id: s.id.clone(),
                })
                .await?;
            if let ServerMsg::SessionUpdated(info) = reply {
                slot.lock().sessions.insert(info.id.clone(), info);
            }
            Ok(format!(
                "Stopped {}; its branch and work are kept.",
                describe(&slot, &s)
            ))
        }
        ANSWER_PROMPT => {
            let (slot, s) = session_of(pool, args)?;
            let answer = arg(args, "answer").ok_or("answer is required.")?;
            // A confirmed read-back is pinned: to that very permission
            // prompt (`request_id`), or as a message (`as_message`).
            let pinned = arg(args, "request_id").filter(|_| confirmed);
            let as_message =
                confirmed && args.get("as_message").and_then(Value::as_bool) == Some(true);
            let permission = match pinned {
                Some(rid) => {
                    let ask = slot
                        .lock()
                        .permissions
                        .get(rid)
                        .filter(|p| p.session_id == s.id)
                        .cloned();
                    match ask {
                        Some(ask) => Some(ask),
                        None => {
                            return Err(format!(
                                "Refused: the permission prompt that was read back isn't waiting \
                                 in {} any more (answered or gone). Nothing was sent.",
                                describe(&slot, &s)
                            ));
                        }
                    }
                }
                None if as_message => None,
                None => waiting_permission(&slot, &s.id),
            };
            if let Some(ask) = permission {
                let Some(allow) = yes_or_no(answer) else {
                    return Err(format!(
                        "{} is asking permission for {} ({}): answer yes or no.",
                        describe(&slot, &s),
                        ask.tool_name,
                        ask.summary
                    ));
                };
                // Not read back (the everyday path): a prompt that turned
                // up risky since (or in the meantime) isn't allowed on a
                // plain yes.
                if allow
                    && !confirmed
                    && let Some(why) = risky_text(&format!("{} {}", ask.tool_name, ask.summary))
                {
                    return Err(format!(
                        "Refused: {} now asks to allow {} ({}), and {why}: that needs a read-back. \
                         Call answer_prompt again to read it back to the user. Nothing was sent.",
                        describe(&slot, &s),
                        ask.tool_name,
                        ask.summary.trim()
                    ));
                }
                slot.request(ClientMsg::PermissionReply {
                    session_id: s.id.clone(),
                    request_id: ask.request_id.clone(),
                    allow,
                })
                .await?;
                slot.lock().permissions.remove(&ask.request_id);
                return Ok(format!(
                    "{} {} for {}.",
                    if allow { "Allowed" } else { "Denied" },
                    ask.tool_name,
                    describe(&slot, &s)
                ));
            }
            let msg = match s.view {
                ViewMode::Chat => ClientMsg::ChatSend {
                    session_id: s.id.clone(),
                    blocks: vec![ContentBlock::Text(answer.to_string())],
                },
                // The terminal: typed, then Enter.
                ViewMode::Console => ClientMsg::PtyInput {
                    session_id: s.id.clone(),
                    bytes: format!("{answer}\r").into_bytes(),
                },
            };
            slot.request(msg).await?;
            Ok(format!("Sent {answer:?} to {}.", describe(&slot, &s)))
        }
        END_SESSION | DISCARD_BRANCH => {
            let (slot, s) = session_of(pool, args)?;
            let keep_branch = name == END_SESSION;
            let reply = slot
                .request(ClientMsg::EndSession {
                    session_id: s.id.clone(),
                    cleanup: true,
                    keep_branch,
                })
                .await?;
            slot.lock().sessions.remove(&s.id);
            let mut text = if keep_branch {
                format!(
                    "Ended {}; branch {} is kept.",
                    describe(&slot, &s),
                    s.branch
                )
            } else {
                format!(
                    "Ended {} and deleted branch {}.",
                    describe(&slot, &s),
                    s.branch
                )
            };
            if let ServerMsg::MergeResult(r) = reply
                && !r.message.trim().is_empty()
            {
                text.push(' ');
                text.push_str(r.message.trim());
            }
            Ok(text)
        }
        MERGE => {
            let (slot, s) = session_of(pool, args)?;
            let pr = args
                .get("pull_request")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let strategy = if pr {
                MergeStrategy::PullRequest {
                    title: session_name(&s),
                    body: String::new(),
                }
            } else {
                MergeStrategy::Local
            };
            let reply = slot
                .request(ClientMsg::Merge {
                    session_id: s.id.clone(),
                    strategy,
                })
                .await?;
            let ServerMsg::MergeResult(r) = reply else {
                return Err(format!("unexpected reply: {reply:?}"));
            };
            let who = describe(&slot, &s);
            if !r.ok {
                let mut why = format!("Couldn't merge {who}: {}", r.message.trim());
                if !r.conflicts.is_empty() {
                    why.push_str(&format!(" Conflicts in: {}.", r.conflicts.join(", ")));
                }
                return Err(why);
            }
            Ok(match r.pr_url {
                Some(url) => format!("Opened a pull request for {who}: {url}"),
                None => format!("Merged {who}. {}", r.message.trim())
                    .trim()
                    .to_string(),
            })
        }
        other => Err(format!("unknown tool {other:?}")),
    }
}

/// The session `args["session"]` names.
fn session_of(pool: &HostPool, args: &Value) -> Result<(Arc<Slot>, SessionInfo), String> {
    let q = arg(args, "session").ok_or("session is required: a session id or title.")?;
    one_session(pool, q)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_write_tools_are_listed_and_not_read_only() {
        let names: Vec<&str> = specs().iter().map(|t| t.name).collect();
        assert_eq!(
            names,
            [
                START_SESSION,
                STOP_SESSION,
                ANSWER_PROMPT,
                END_SESSION,
                DISCARD_BRANCH,
                MERGE,
                OPEN_GUI,
                CONFIRM
            ]
        );
        assert!(specs().iter().all(|t| !t.read_only));
        assert!(is_action(MERGE) && !is_action("list_hosts"));
    }

    #[tokio::test]
    async fn open_gui_is_risky_only_when_it_starts_a_risky_session() {
        let (hub, _) = crate::hub::tests::hub();
        let pool = HostPool::new(hub, "vibed".into(), Default::default());
        let tier = |args: Value| classify(&pool, OPEN_GUI, &args).0;
        assert_eq!(
            tier(json!({"project": "p", "prompt": "rm -rf x"})),
            Tier::Everyday
        );
        assert_eq!(
            tier(json!({"project": "p", "start_session": true, "prompt": "rm -rf x"})),
            Tier::Risky
        );
        assert_eq!(
            tier(json!({"project": "p", "start_session": true, "prompt": "fix it"})),
            Tier::Everyday
        );
    }

    #[test]
    fn yes_and_no() {
        assert_eq!(yes_or_no("Yeah, go ahead."), Some(true));
        assert_eq!(yes_or_no("allow it"), Some(true));
        assert_eq!(yes_or_no("No."), Some(false));
        assert_eq!(yes_or_no("don't"), Some(false));
        assert_eq!(yes_or_no("use the second option"), None);
    }
}
