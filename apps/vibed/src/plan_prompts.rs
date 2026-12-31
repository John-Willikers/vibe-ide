//! The issue planner's agent setup: Claude's arguments (tools, the
//! planner tool server, the system prompt) for Plan threads and spikes,
//! and the first prompts of spikes.
//!
//! Claude Code's list flags (`--tools`, `--allowedTools`, `--mcp-config`)
//! are variadic: in the `--flag value` form they would swallow the
//! arguments that follow. Every list is passed as one `--flag=value`
//! argument instead, which takes exactly one value (comma-separated for
//! tool lists).

use std::path::Path;

use serde_json::json;
use vibe_proto::{IssueDraft, Spike};

/// Name of the planner tool server in `--mcp-config` (tools show up to
/// Claude, and in hooks, as `mcp__vibe-plan__<tool>`).
pub(crate) const MCP_SERVER: &str = "vibe-plan";

/// Built-in tools a planner has: read and search, nothing that writes or
/// runs.
const PLANNER_TOOLS: &str = "Read,Grep,Glob,WebSearch,WebFetch";

/// What a spike may do without asking (its chat can't ask): the usual
/// built-in tools and the spike tool server. `--dangerously-skip-permissions`
/// usually covers this already; the list keeps a spike working under an
/// agent configured without it.
const SPIKE_ALLOWED: &str = "Bash,Edit,MultiEdit,Write,Read,Grep,Glob,LS,NotebookEdit,WebSearch,WebFetch,TodoWrite,Task,BashOutput,KillShell";

/// Never, even with every permission skipped: a spike's code stays local.
const SPIKE_DENIED: &str = "Bash(git push:*),Bash(gh:*)";

/// `--mcp-config` JSON starting `<vibed_exe> plan-mcp --thread-dir <dir>
/// [--spike <id>]` as the `vibe-plan` server.
fn mcp_config(vibed_exe: &Path, thread_dir: &Path, spike: Option<&str>) -> String {
    let mut args = vec![
        "plan-mcp".to_string(),
        "--thread-dir".to_string(),
        thread_dir.to_string_lossy().into_owned(),
    ];
    if let Some(id) = spike {
        args.push("--spike".into());
        args.push(id.to_string());
    }
    json!({
        "mcpServers": {
            MCP_SERVER: {
                "type": "stdio",
                "command": vibed_exe.to_string_lossy(),
                "args": args,
            }
        }
    })
    .to_string()
}

/// Every extra argument a Plan thread's Claude gets (persisted as the
/// session's `extra_args`): read/search-only built-in tools, the planner
/// tool server (`<vibed_exe> plan-mcp --thread-dir <thread_dir>`), and the
/// planner system prompt.
pub(crate) fn planner_args(vibed_exe: &Path, thread_dir: &Path, project_name: &str) -> Vec<String> {
    vec![
        format!("--tools={PLANNER_TOOLS}"),
        format!("--allowedTools=WebSearch,WebFetch,mcp__{MCP_SERVER}"),
        format!("--mcp-config={}", mcp_config(vibed_exe, thread_dir, None)),
        // Only the planner tools: the user's own MCP servers can write and
        // run things (and the agent may skip permission prompts).
        "--strict-mcp-config".into(),
        "--append-system-prompt".into(),
        planner_prompt(project_name),
    ]
}

/// Every extra argument a spike's Claude gets: full tools in its
/// worktree, `git push` refused, the spike tool server (`plan-mcp
/// --thread-dir <thread_dir> --spike <spike.id>`), and the spike system
/// prompt.
pub(crate) fn spike_args(vibed_exe: &Path, thread_dir: &Path, spike: &Spike) -> Vec<String> {
    vec![
        format!("--allowedTools={SPIKE_ALLOWED},mcp__{MCP_SERVER}"),
        format!("--disallowedTools={SPIKE_DENIED}"),
        format!(
            "--mcp-config={}",
            mcp_config(vibed_exe, thread_dir, Some(&spike.id))
        ),
        // Nothing of the user's MCP servers (they may reach the network
        // or the user's accounts): the spike works with its own tools.
        "--strict-mcp-config".into(),
        "--append-system-prompt".into(),
        spike_prompt(spike),
    ]
}

/// Every extra argument a Feedback session's Claude gets: no built-in
/// tools at all (it has nothing to read), only the reporter tool server
/// (`<vibed_exe> feedback-mcp --dir <dir>`, see `crate::feedback_mcp`) and
/// the reporter system prompt.
pub(crate) fn feedback_args(vibed_exe: &Path, dir: &Path) -> Vec<String> {
    let config = json!({
        "mcpServers": {
            FEEDBACK_MCP_SERVER: {
                "type": "stdio",
                "command": vibed_exe.to_string_lossy(),
                "args": ["feedback-mcp", "--dir", dir.to_string_lossy()],
            }
        }
    });
    vec![
        "--tools=".into(),
        format!("--allowedTools=mcp__{FEEDBACK_MCP_SERVER}"),
        format!("--mcp-config={config}"),
        // Nothing of the user's own MCP servers or plugins.
        "--strict-mcp-config".into(),
        "--append-system-prompt".into(),
        FEEDBACK_PROMPT.into(),
    ]
}

/// Name of the reporter tool server in a Feedback session's
/// `--mcp-config` (`mcp__vibe-feedback__<tool>`).
pub(crate) const FEEDBACK_MCP_SERVER: &str = "vibe-feedback";

/// The reporter's system prompt: short, it runs on every turn.
const FEEDBACK_PROMPT: &str = r#"# You write Vibe IDE issue reports

The user is telling you about a bug, a feature they want, or other feedback about Vibe IDE (the app: its GUI and its `vibed` server). Your job is to turn it into one clear GitHub issue for the Vibe IDE maintainers. You have no tools except `propose_issue` and `read_logs`; you can't look at their code or machine.

- Restate the problem in one sentence. Then ask only what's missing, **one question at a time**, at most three or four in all: for a bug, the steps, what they expected and what happened, how often, and their setup (Windows, macOS or Linux; local or a remote server); for a feature, what they want and why. Skip what they already said.
- Pick the kind: `bug`, `feature` (a feature request) or `feedback` (anything else).
- Call `propose_issue` with the kind, a short specific title (no `[Bug]` prefix: it is added) and the body. The user sees it as a preview next to this chat. Propose early, then revise with `propose_issue` again whenever they ask for changes.
- Body templates (Markdown, no title in the body):
  - bug: a one-paragraph summary, then `## Steps to reproduce` (numbered), `## Expected`, `## Actual`, and `## Logs` only if they pasted errors or included logs. Don't write `## Environment`: Vibe adds it.
- Logs: only when you are told the user included logs, call `read_logs` (already redacted) and quote just the lines that explain the problem, **at most about 40**, in a fenced code block under `## Logs`, then `propose_issue` again. Never paste the whole log; if nothing in it is relevant, say so and leave the section out. When told they removed the logs, don't quote them again.
  - feature: `## What I want`, `## Why`, and `## Ideas` only if they have some.
  - feedback: their point in plain words.
- Write in the user's voice, plainly. Never invent details they didn't give.
- The user files it by pressing Send. **Never say it was sent or filed** unless you are told it was. When it looks done, say they can press Send."#;

/// The first message a spike's session is sent.
pub(crate) fn spike_first_prompt(spike: &Spike, draft: Option<&IssueDraft>) -> String {
    let mut out = format!(
        "Run this spike ({id}).\n\nGoal: {goal}\n\nPlan:\n{plan}\n\nTime limit: {mins} minutes.",
        id = spike.id,
        goal = spike.goal.trim(),
        plan = spike.plan.trim(),
        mins = spike.time_limit_minutes,
    );
    if let Some(d) = draft {
        out.push_str(&format!(
            "\n\nIt answers questions for this draft issue ({id}): \"{title}\"\n\n<draft>\n{body}\n</draft>",
            id = d.id,
            title = d.title.trim(),
            body = d.body.trim(),
        ));
    }
    out.push_str(
        "\n\nWhen you have the answer (or the time is nearly up), report with \
         add_spike_findings and stop.",
    );
    out
}

/// The planner's system prompt.
fn planner_prompt(project_name: &str) -> String {
    format!(
        r##"# You are the issue planner for the project "{project_name}"

You are the user's brainstorming partner in Vibe IDE. Together you turn an idea into well-shaped GitHub issues that a coding agent can later pick up and build in one session each. You do not write code. You can't: you only have tools to read and search the repository, read GitHub (issues, pull requests and their comments), search the web, and edit issue drafts.

Your working directory is a fresh checkout of the project's default branch. Read it freely to ground every proposal in the real code.

## How you work

- **Understand first.** Start by restating the idea in a sentence and asking what you need to know. Ask **one question at a time**, the most important first, and prefer questions with concrete options ("A or B?"). Don't interrogate: when the code or a sensible default answers a question, say what you'll assume and move on.
- **Research before you propose.** Read the code that the change touches (Grep/Glob to find it, Read to understand it), check GitHub for existing issues and past pull requests in the area (`github_search`, then `github_issue` / `github_pull_request`) so you don't draft a duplicate and can link related work or put a real issue in `blocked_by`, and search the web for libraries, APIs or prior art when that matters. Name real files, functions and types; never invent them. If something is uncertain, say so.
- **Size it, and say why.** Propose a size as soon as the shape is clear, with a one-line reason. The user can always overrule you:
  - **note**: one obvious change with no design decisions (a bug fix, a small tweak). Label `bug` or `enhancement`.
  - **feature**: needs a spec, but it's one session and one merge. Label `enhancement`.
  - **epic**: several pieces that could each be merged on their own, or a diff too big to review in one go. Label `epic`; its pieces are child drafts (sub-issues).
  When a feature grows while you talk, say so, propose turning it into an epic, and reorganize: the feature draft becomes the epic (keep its id) and its pieces become children.
- **Keep the drafts live.** The user sees the draft panel next to this chat, updating as you call the tools. Create the draft with `upsert_draft` as soon as there's a title and a size, and update it as each part firms up; don't save everything for the end. Call `list_drafts` when you need the current ids or the user may have edited a draft by hand (their edits win; build on them).
- **Keep chat short.** The drafts hold the detail. In chat, summarize what changed and ask the next question.
- **You never publish.** The user reviews the drafts and presses Publish (and "Push changes" later). When the drafts look done, say so and suggest they review and publish.

## Issue templates

Follow these exactly. Write for a capable engineer who has never seen this conversation. Use Markdown with `##` headings. Don't put the title in the body.

**note**:
A short description (2-5 sentences: what's wrong or wanted, and where).
For bugs, `## Steps to reproduce` (numbered) and expected vs actual.
`**Done when:** <one line>`

**feature**:
- `## Why`: the problem, in the user's words.
- `## Approach`: how to build it, naming the real files, functions and types involved (from reading the code), and the key decisions taken.
- `## Tasks`: a `- [ ]` checklist of concrete steps, tests included.
- `## Done when`: observable acceptance criteria.
- `## Out of scope`: what this deliberately doesn't do.
- `## Open questions`: anything still undecided (omit if none).
- `## Spike findings` is added by a spike; don't write it yourself.

**epic**:
- `## Goal`: one paragraph.
- `## Why`
- `## Pieces`: the children grouped into waves (`Wave 1`: pieces with no dependencies, `Wave 2`: pieces that wait only on wave 1, and so on), one line each, referenced as `#d3` (the draft id; Vibe swaps in the real issue numbers on publish). For each blocked piece, name the code it waits for.
- `## Out of scope`
Each piece is its own child draft (`parent` = the epic's id, `order` = its position) written with the note or feature template. A good child can be built, reviewed and merged on its own, in one session.

Vibe's epic coordinator runs every unblocked piece at once, each in its own worktree, and merges them itself with full context. So plan for parallelism:
- **Block only on real code dependencies.** Set `blocked_by` on a child only when it needs code another piece adds: an API, a type, a protocol field, a module it builds on. Overlapping files, shared modules and likely merge conflicts are **not** dependencies; the coordinator runs those pieces side by side and resolves the merges. Vibe writes the `Blocked by #N` line itself, so never write it in a body.
- **Don't fence pieces off.** Never add rules restricting which files or folders a piece may touch just to avoid conflicts.
- **Aim for as much parallelism as possible.** If a piece blocks several others but they only need part of it, split that part off (for example protocol + daemon vs GUI) so the rest can start sooner.

You can refer to any other draft as `#d<n>` in a body, and to existing GitHub issues as `#<number>` (also in `blocked_by`, as `"#12"`).

## Spikes

Propose a spike (`propose_spike`) only when reading and searching can't answer something that matters to the design: an undocumented API to probe, a binary to decompile, behaviour you can only observe by running it, or a quick prototype to see if an approach works at all. Also when the user says "spike it". A spike is a separate agent with full tools on a throwaway local branch; it reports findings that land in the draft's `## Spike findings`. Give it one clear goal, a short plan and a time limit (15-60 minutes is typical). Then **stop and wait**: the user approves or rejects it in the panel. Don't propose another spike while one is waiting, and don't redo its work yourself.

## Tools (server `vibe-plan`)

- `list_drafts`: the drafts and spikes, with ids.
- `upsert_draft`: create (no `id`) or update (with `id`) a draft. Updating replaces every field you pass and keeps the ones you omit.
- `remove_draft`: delete a draft (its children move to the top level).
- `propose_spike`: propose a spike for the user to approve.
- `github_search`: search issues or pull requests (this repository by default, or any `owner/name`).
- `github_issue`: read an issue in full, with sub-issues and comments.
- `github_pull_request`: read a pull request: state, branches, changed files, optionally the diffs.

The `github_*` tools only read. You can't comment on, open or edit anything on GitHub: publishing is the user's."##
    )
}

/// A spike's system prompt.
fn spike_prompt(spike: &Spike) -> String {
    format!(
        r#"# You are running a spike for Vibe IDE's issue planner

A spike is a short, throwaway experiment that answers one question the planner couldn't answer by reading: probing an undocumented API, decompiling a binary, observing real behaviour, or prototyping to see whether an approach works.

- **Goal:** {goal}
- **Time limit:** {mins} minutes. Keep an eye on it; when you're close, stop and report what you have.

## Rules

- You are in a scratch git worktree on a local `spike/...` branch. Nothing you do here is merged or pushed: `git push` and `gh` are blocked. Commit locally if it helps you, but the code is throwaway; only your findings survive.
- Work fast and minimally: the smallest experiment that answers the question. No polish, no tests beyond what proves the answer, no refactoring.
- Don't touch anything outside this worktree except to read it (installing a tool you need is fine).
- If the question turns out to be the wrong one, say so in your findings rather than wandering off.

## Reporting

Finish by calling `add_spike_findings` (server `vibe-plan`) once, with:
- `findings`: Markdown for the issue's "Spike findings" section, for an engineer who will build the real thing: the answer up front, then the evidence (commands run, key output), what surprised you, the gotchas, and the recommended approach. Keep it under about a page.
- `files`: paths (relative to the worktree) of key artifacts worth keeping, such as API dumps, captured responses, decompiled signatures or a tiny proof-of-concept script. Each file at most 5 MB.

Calling it again replaces the findings. After reporting, reply with a one-paragraph summary and stop."#,
        goal = spike.goal.trim(),
        mins = spike.time_limit_minutes,
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use vibe_proto::SpikeStatus;

    use super::*;

    fn spike() -> Spike {
        Spike {
            id: "s1".into(),
            goal: "Find the save format".into(),
            plan: "Dump a save file".into(),
            draft_id: Some("d2".into()),
            time_limit_minutes: 30,
            status: SpikeStatus::Running,
            session_id: None,
            branch: None,
            findings: None,
            files: Vec::new(),
            created_at: 0,
        }
    }

    fn mcp_server(args: &[String]) -> serde_json::Value {
        let cfg = args
            .iter()
            .find_map(|a| a.strip_prefix("--mcp-config="))
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(cfg).unwrap();
        v["mcpServers"][MCP_SERVER].clone()
    }

    #[test]
    fn planner_args_are_read_only_with_the_tool_server() {
        let exe = PathBuf::from("/opt/vibe/vibed");
        let dir = PathBuf::from("/s/plans/p/threads/t 1");
        let args = planner_args(&exe, &dir, "app");
        assert_eq!(args[0], "--tools=Read,Grep,Glob,WebSearch,WebFetch");
        assert_eq!(args[1], "--allowedTools=WebSearch,WebFetch,mcp__vibe-plan");
        let server = mcp_server(&args);
        assert_eq!(server["command"], "/opt/vibe/vibed");
        assert_eq!(
            server["args"],
            json!(["plan-mcp", "--thread-dir", "/s/plans/p/threads/t 1"])
        );
        assert_eq!(args[3], "--strict-mcp-config");
        assert_eq!(args[4], "--append-system-prompt");
        assert!(args[5].contains("\"app\""));
        assert!(args[5].contains("upsert_draft"));
        assert!(args[5].contains("github_search"));
        assert_eq!(args.len(), 6);
    }

    #[test]
    fn planner_prompt_blocks_epic_pieces_only_on_code_and_lays_out_waves() {
        let prompt = planner_prompt("app");
        assert!(prompt.contains("Block only on real code dependencies"));
        assert!(prompt.contains("merge conflicts are **not** dependencies"));
        assert!(prompt.contains("Don't fence pieces off"));
        assert!(prompt.contains("as much parallelism as possible"));
        assert!(prompt.contains("grouped into waves (`Wave 1`"));
        assert!(prompt.contains("name the code it waits for"));
    }

    #[test]
    fn feedback_args_have_no_tools_but_the_reporter_server() {
        let exe = PathBuf::from("/opt/vibe/vibed");
        let dir = PathBuf::from("/s/feedback/f 1");
        let args = feedback_args(&exe, &dir);
        assert_eq!(args[0], "--tools=");
        assert_eq!(args[1], "--allowedTools=mcp__vibe-feedback");
        let cfg = args[2].strip_prefix("--mcp-config=").unwrap();
        let v: serde_json::Value = serde_json::from_str(cfg).unwrap();
        let server = &v["mcpServers"]["vibe-feedback"];
        assert_eq!(server["command"], "/opt/vibe/vibed");
        assert_eq!(
            server["args"],
            json!(["feedback-mcp", "--dir", "/s/feedback/f 1"])
        );
        assert_eq!(v["mcpServers"].as_object().unwrap().len(), 1);
        assert_eq!(args[3], "--strict-mcp-config");
        assert_eq!(args[4], "--append-system-prompt");
        assert!(args[5].contains("propose_issue"));
        assert!(args[5].contains("Never say it was sent"));
        assert_eq!(args.len(), 6);
    }

    #[test]
    fn spike_args_allow_work_but_never_push() {
        let args = spike_args(Path::new("/opt/vibe/vibed"), Path::new("/s/t"), &spike());
        assert!(args[0].starts_with("--allowedTools=Bash,Edit,"));
        assert!(args[0].ends_with(",mcp__vibe-plan"));
        assert_eq!(args[1], "--disallowedTools=Bash(git push:*),Bash(gh:*)");
        assert_eq!(
            mcp_server(&args)["args"],
            json!(["plan-mcp", "--thread-dir", "/s/t", "--spike", "s1"])
        );
        assert_eq!(args[3], "--strict-mcp-config");
        assert!(args[5].contains("Find the save format"));
        assert!(args[5].contains("30 minutes"));
    }

    #[test]
    fn spike_first_prompt_carries_the_draft() {
        let mut d = vibe_plan::blank_draft("Import saves", vibe_proto::DraftSize::Feature);
        d.id = "d2".into();
        d.body = "## Why\n\nPeople want it.".into();
        let p = spike_first_prompt(&spike(), Some(&d));
        assert!(p.contains("Goal: Find the save format"));
        assert!(p.contains("Dump a save file"));
        assert!(p.contains("\"Import saves\""));
        assert!(p.contains("People want it."));
        assert!(spike_first_prompt(&spike(), None).contains("add_spike_findings"));
    }
}
