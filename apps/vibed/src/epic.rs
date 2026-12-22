//! An Epic session ([`IssueSessionMode::Epic`]): one session whose Claude
//! coordinates an epic. It never implements a sub-issue itself: each one
//! goes to a background `epic-worker` sub-agent (its own worktree and
//! branch, made from the session's HEAD thanks to `worktree.baseRef:
//! "head"` in the session settings), an `epic-reviewer` sub-agent reviews
//! it, and the coordinator merges it into the session branch, in waves
//! that respect `blocked_by`. The user merges the session once.
//!
//! Workers' worktrees are `<main checkout>/.claude/worktrees/agent-<id>`
//! (Claude Code's layout), so starting an Epic session keeps that folder
//! out of the repository's `git status` ([`WORKTREES_EXCLUDE`]).
//!
//! [`IssueSessionMode::Epic`]: vibe_proto::IssueSessionMode::Epic

use serde_json::{Value, json};
use vibe_config::agents::SESSION_MCP_SERVER;
use vibe_proto::IssueInfo;

use crate::issues::{clip, issue_intro, title_of};

/// The `.git/info/exclude` entry for the workers' worktrees.
pub(crate) const WORKTREES_EXCLUDE: &str = "/.claude/worktrees/";
/// Longest epic body in the coordinator's prompt (bytes).
const MAX_EPIC_BODY: usize = 8_000;
/// Longest sub-issue body in a worker brief.
const MAX_CHILD_BODY: usize = 8_000;

/// What the `epic-worker` sub-agent is told, whatever the issue.
const WORKER_PROMPT: &str = "You are an epic-worker. You implement one GitHub sub-issue of an \
epic, given in your brief, in your own git worktree: a branch made for you from the \
coordinator's branch, which already holds the work of the sub-issues yours depends on.

- Stay in your worktree, on its branch. Don't switch branches or touch other worktrees.
- Implement the issue, following its approach and tasks (check them against the code first: \
it may have moved on). Keep to its scope, add the tests it calls for, and run the project's \
checks and tests.
- Commit your work on your branch (as many commits as you like) and leave the worktree clean.
- Tick each of your issue's tasks with complete_task (the vibe-session tools; get_plan lists \
their numbers) as soon as it is really done. Record small side work with add_found_task.
- Never merge, rebase onto other branches, push, open pull requests or close issues: the \
coordinator reviews your branch and merges it.
- Don't ask questions: nobody will answer. Make sensible choices and say what they were.
- When you're asked for changes after a review, make them on the same branch and commit again.

End your report with what you did, the tests you ran and their result, and anything left \
undone, then exactly these two lines, filled from `git branch --show-current` and \
`git rev-parse HEAD` run in your worktree:
Branch: <branch>
HEAD: <commit>";

/// What the `epic-reviewer` sub-agent is told.
const REVIEWER_PROMPT: &str = "You are an epic-reviewer. You review one worker's branch for a \
sub-issue of an epic before the coordinator merges it. You are read-only: never edit or write \
files, commit, check out, merge, reset or otherwise change any branch or worktree. Use Bash \
only for read-only commands (git diff, git log, git show, git status, ls); don't build or run \
tests, the coordinator runs them after merging.

Review `git diff <session branch>...<worker branch>` (both named in your brief) against the \
sub-issue's tasks and its `## Done when`: is it correct and complete, are the tests it calls \
for there, does it keep to the issue's scope, does it fit the surrounding code?

Answer with `APPROVE` on the first line, then any short notes; or with `CHANGES REQUIRED` on \
the first line, then a numbered list of the changes that must be made (each concrete: file, \
what's wrong, what to do). Nits that don't block the merge go in notes, not in the list.";

/// The `--agents` JSON defining `epic-worker` and `epic-reviewer`.
pub(crate) fn agents_json() -> Value {
    let mcp = |tool: &str| format!("mcp__{SESSION_MCP_SERVER}__{tool}");
    json!({
        "epic-worker": {
            "description": "Implements one sub-issue of the epic in its own git worktree, \
                commits on its own branch, never merges. Reports its branch and HEAD at the end.",
            "prompt": WORKER_PROMPT,
            "isolation": "worktree",
            "background": true,
            "tools": [
                "Bash", "Read", "Write", "Edit", "Glob", "Grep",
                mcp("complete_task"), mcp("add_found_task"), mcp("get_plan"),
            ],
            "mcpServers": [SESSION_MCP_SERVER],
        },
        "epic-reviewer": {
            "description": "Read-only reviewer of one worker branch against its sub-issue. \
                Answers APPROVE or CHANGES REQUIRED with a list.",
            "prompt": REVIEWER_PROMPT,
            "tools": ["Read", "Glob", "Grep", "Bash"],
        },
    })
}

/// The coordinator session's extra agent arguments: `--agents <json>`.
pub(crate) fn agents_args() -> Vec<String> {
    vec!["--agents".into(), agents_json().to_string()]
}

/// The coordinator's first prompt: the epic, each open child (`children`,
/// blockers first) with its in-epic `blocked_by` and its worker brief, the
/// Plan thread summary, and the workflow.
pub(crate) fn coordinator_prompt(
    epic: &IssueInfo,
    children: &[&IssueInfo],
    thread: Option<String>,
) -> String {
    let n = epic.number;
    let mut out = format!(
        "You are the coordinator of an Epic session for GitHub epic #{n}: {title}\n{url}\n\n\
         <epic>\n{body}\n</epic>",
        title = epic.title.trim(),
        url = epic.url,
        body = clip(&vibe_plan::body::strip_marker(&epic.body), MAX_EPIC_BODY),
    );
    if let Some(t) = thread {
        out.push_str(&format!("\n\n<plan-thread>\n{t}\n</plan-thread>"));
    }
    out.push_str(
        "\n\nIts open sub-issues follow, blockers first. `blocked-by` lists the sub-issues of \
         this epic each one waits for (anything else it names is already done or outside the \
         epic). Each holds its worker brief: give it to the sub-issue's epic-worker word for \
         word.",
    );
    for c in children {
        let blocked: Vec<String> = c
            .blocked_by
            .iter()
            .filter(|b| children.iter().any(|o| o.number == **b))
            .map(|b| format!("#{b}"))
            .collect();
        out.push_str(&format!(
            "\n\n<sub-issue number=\"{num}\" title=\"{title}\" blocked-by=\"{blocked}\">\n\
             {brief}\n</sub-issue>",
            num = c.number,
            title = c.title.trim().replace('"', "'"),
            blocked = blocked.join(" "),
            brief = worker_brief(c, epic),
        ));
    }
    let mut closes: Vec<String> = children.iter().map(|c| format!("#{}", c.number)).collect();
    closes.push(format!("#{n}"));
    out.push_str(&format!(
        "\n\n## How you work\n\
         You coordinate: you never implement a sub-issue yourself. Run on your own from start \
         to finish: don't ask the user anything and don't stop between waves or merges. The \
         only stop is the final summary; the user reviews the whole result once, in the merge \
         panel.\n\n\
         1. Call get_plan (the vibe-session tools) to see every issue's tasks, and note this \
         session's branch (`git branch --show-current`).\n\
         2. Start a wave: an `epic-worker` sub-agent for every sub-issue not yet merged or \
         skipped whose `blocked-by` sub-issues are all merged into this session's branch, \
         each given its worker brief. Workers run in the background, each in its own worktree \
         branched from this branch's HEAD when it starts, so never start a sub-issue before \
         its blockers are merged. While workers run, wait for their results; don't poll.\n\
         3. When a worker finishes, read its branch and commit from the end of its report. \
         Run an `epic-reviewer` sub-agent on it, giving it the sub-issue's number, title, \
         tasks and `## Done when`, the worker's branch and this session's branch. It answers \
         APPROVE or CHANGES REQUIRED with a list.\n\
         4. Changes required: send the list back to the same worker (SendMessage to it) to fix \
         on its branch; if it can't be resumed, start a new epic-worker with the brief plus \
         \"First run `git merge <the old branch>` in your worktree, then make these changes: \
         ...\". Then review again. A sub-issue that fails review twice is stuck.\n\
         5. Approved: from this worktree, `git merge --no-ff <worker branch> -m \"Merge #N: \
         <title>\"`, then run the project's checks and tests. If they fail, make the small \
         integration fix they need and commit it, or undo the merge (`git reset --hard \
         ORIG_HEAD`). A sub-issue whose merge can't be made to pass is stuck.\n\
         6. Clean up each worker once you're done with it (merged or stuck): `git worktree \
         remove --force <its worktree>` (under `.claude/worktrees/` of the main checkout; \
         `git worktree list` shows it) and `git branch -D <its branch>`. Nothing else removes \
         them.\n\
         7. A stuck sub-issue is skipped, and so is every sub-issue blocked by it (directly or \
         through others). Note why, and keep going with the rest.\n\
         8. After each merge, start the sub-issues it unblocked. Repeat until every sub-issue \
         is merged or skipped and no worker is running.\n\
         9. Check that `git worktree list` and `git branch --list 'worktree-agent-*'` show no \
         workers left, then post the summary and stop: what merged (one line each, with the \
         reviewer's notes), what was skipped and why, and the checks and tests you ran.\n\n\
         ## Rules\n\
         - Never write a sub-issue's code yourself; your own commits are merges and small \
         fixes that make a merge pass the tests.\n\
         - Stay on this session's branch. Don't push, open pull requests, close issues or \
         merge into the default branch: merging this session closes {} on GitHub.\n\
         - Workers tick their sub-issue's tasks with complete_task. Tick the epic's own tasks \
         (#{n}) yourself as they're done, and record side work with add_found_task.\n\
         - Don't write plan or progress Markdown files: the issues are the plan.",
        closes.join(", ")
    ));
    out
}

/// What one sub-issue's worker is asked to do: the issue (as a session's
/// first prompt has it) and where its work goes.
fn worker_brief(child: &IssueInfo, epic: &IssueInfo) -> String {
    let mut out = issue_intro(child, None, MAX_CHILD_BODY);
    out.push_str(&format!(
        "\n\nIt is a sub-issue of epic {epic}; other sub-issues are separate work, built by \
         other workers. Implement it on your worktree's branch, following the issue's approach \
         and tasks (check them against the code first: it may have moved on). Keep to its \
         scope, add the tests it calls for, and commit as you go. Tick #{n}'s tasks with \
         complete_task as soon as each is really done. Don't merge, push or close issues: the \
         coordinator reviews and merges your branch.",
        epic = title_of(epic),
        n = child.number,
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agents_define_an_isolated_background_worker_and_a_reviewer() {
        let v = agents_json();
        let w = &v["epic-worker"];
        assert_eq!(w["isolation"], "worktree");
        assert_eq!(w["background"], true);
        assert_eq!(w["mcpServers"], json!(["vibe-session"]));
        let tools: Vec<&str> = w["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t.as_str().unwrap())
            .collect();
        for t in ["Bash", "Edit", "mcp__vibe-session__complete_task"] {
            assert!(tools.contains(&t), "{t}");
        }
        assert!(w["prompt"].as_str().unwrap().contains("git rev-parse HEAD"));
        let r = &v["epic-reviewer"];
        assert!(r.get("isolation").is_none());
        assert!(r.get("background").is_none());
        assert_eq!(r["tools"], json!(["Read", "Glob", "Grep", "Bash"]));
        assert!(r["prompt"].as_str().unwrap().contains("CHANGES REQUIRED"));
        let args = agents_args();
        assert_eq!(args[0], "--agents");
        let parsed: Value = serde_json::from_str(&args[1]).unwrap();
        assert_eq!(parsed, v);
    }
}
