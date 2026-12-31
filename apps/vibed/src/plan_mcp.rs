//! `vibed plan-mcp`: the planner tool server, an MCP server on stdio that
//! Claude starts for a Plan thread (and a spike). Its tools edit the
//! thread's drafts and spikes in the plan store directly (under the
//! store's lock); the daemon sees each tool call through its PostToolUse
//! hook and pushes the new state to clients.
//!
//! ```text
//! vibed plan-mcp --thread-dir <dir>                  planner tools (drafts,
//!                                                    spikes, read-only GitHub)
//! vibed plan-mcp --thread-dir <dir> --spike <id>     spike tools
//! ```
//!
//! The transport is MCP's stdio one: newline-delimited JSON-RPC 2.0. It
//! speaks the `initialize`-handshake protocol revisions (2024-11-05 to
//! 2025-11-25); clients that also know the stateless 2026 revision probe
//! with `server/discover` first, get "method not found" and fall back to
//! `initialize`, as that revision specifies. Tool failures are results
//! with `isError: true` (so the model can correct itself), never crashes.

use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use vibe_plan::{PlanError, PlanFile, ThreadStore, blank_draft, body};
use vibe_proto::{DraftSize, IssueDraft, SpikeStatus};

use crate::plan_github;

/// The `initialize`-handshake protocol revisions this server speaks,
/// oldest first. A client asking for another one gets the newest.
pub(crate) const SUPPORTED: [&str; 4] = ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
/// Protocol revision answered when the client asks for one we don't know.
pub(crate) const LATEST: &str = SUPPORTED[SUPPORTED.len() - 1];
/// Largest file `add_spike_findings` keeps.
pub const MAX_SPIKE_FILE: u64 = 5 * 1024 * 1024;
/// Files per `add_spike_findings` call.
const MAX_SPIKE_FILES: usize = 20;
/// Heading of the section spike findings fill in a draft.
pub const FINDINGS_HEADING: &str = "Spike findings";

/// Run the server until stdin closes, then exit.
pub fn run_and_exit() -> ! {
    let args: Vec<String> = std::env::args().skip(2).collect();
    let server = match Server::from_args(&args) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("vibed plan-mcp: {e}");
            eprintln!("usage: vibed plan-mcp --thread-dir <dir> [--spike <spike_id>]");
            std::process::exit(2);
        }
    };
    let stdin = io::stdin();
    let mut out = io::stdout().lock();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        if let Some(reply) = server.handle_line(&line)
            && writeln!(out, "{reply}").and_then(|_| out.flush()).is_err()
        {
            break;
        }
    }
    std::process::exit(0);
}

/// One thread's tool server.
pub struct Server {
    store: ThreadStore,
    /// Spike mode: the spike this server reports for.
    spike: Option<String>,
    /// Where spike file paths are relative to (the spike's worktree).
    cwd: PathBuf,
    /// The planner's read-only GitHub tools' connector (see
    /// [`crate::plan_github`]).
    github: Box<dyn plan_github::Reader>,
}

impl Server {
    /// From `--thread-dir <dir> [--spike <id>]`.
    pub fn from_args(args: &[String]) -> Result<Self, String> {
        let (mut dir, mut spike) = (None, None);
        let mut it = args.iter();
        while let Some(a) = it.next() {
            match a.as_str() {
                "--thread-dir" => dir = it.next().cloned(),
                "--spike" => spike = it.next().cloned(),
                other => return Err(format!("unexpected argument {other:?}")),
            }
        }
        let dir = dir.ok_or("--thread-dir is required")?;
        let cwd = std::env::current_dir().map_err(|e| format!("current directory: {e}"))?;
        Self::new(Path::new(&dir), spike, cwd)
    }

    pub fn new(thread_dir: &Path, spike: Option<String>, cwd: PathBuf) -> Result<Self, String> {
        let store = ThreadStore::open(thread_dir).map_err(|e| e.to_string())?;
        let github = Box::new(plan_github::GhReader::new(cwd.clone()));
        Ok(Self {
            store,
            spike,
            cwd,
            github,
        })
    }

    /// Read GitHub through `r` instead of `gh` (tests).
    pub fn with_github(mut self, r: Box<dyn plan_github::Reader>) -> Self {
        self.github = r;
        self
    }

    /// Answer one JSON-RPC line; `None` for notifications (and replies).
    pub fn handle_line(&self, line: &str) -> Option<Value> {
        let msg: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => return Some(error(Value::Null, -32700, &format!("parse error: {e}"))),
        };
        if msg.is_array() {
            // Batches were dropped from MCP after 2025-03-26.
            return Some(error(Value::Null, -32600, "batches are not supported"));
        }
        let id = msg.get("id").cloned();
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            // A response to something we never send, or junk.
            return id.map(|id| error(id, -32600, "invalid request"));
        };
        let id = id?; // notifications (`notifications/initialized`...) get no reply
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        Some(match method {
            "initialize" => {
                let asked = params["protocolVersion"].as_str().unwrap_or(LATEST);
                let version = SUPPORTED
                    .iter()
                    .find(|v| **v == asked)
                    .copied()
                    .unwrap_or(LATEST);
                ok(
                    id,
                    json!({
                        "protocolVersion": version,
                        "capabilities": {"tools": {}},
                        "serverInfo": {
                            "name": "vibe-plan",
                            "title": "Vibe IDE issue planner",
                            "version": env!("CARGO_PKG_VERSION"),
                        },
                        "instructions": self.instructions(),
                    }),
                )
            }
            "ping" => ok(id, json!({})),
            "tools/list" => ok(id, json!({"tools": self.tools()})),
            "tools/call" => {
                let name = params["name"].as_str().unwrap_or_default();
                let args = match &params["arguments"] {
                    Value::Null => json!({}),
                    v => v.clone(),
                };
                if !self.tool_names().contains(&name) {
                    return Some(error(id, -32602, &format!("unknown tool {name:?}")));
                }
                let result = match self.call(name, &args) {
                    Ok(text) => {
                        json!({"content": [{"type": "text", "text": text}], "isError": false})
                    }
                    Err(text) => {
                        json!({"content": [{"type": "text", "text": text}], "isError": true})
                    }
                };
                ok(id, result)
            }
            other => error(id, -32601, &format!("method not found: {other}")),
        })
    }

    fn instructions(&self) -> &'static str {
        match self.spike {
            None => {
                "Issue drafts of this Plan thread. Shape them as you talk (upsert_draft), \
                 propose a spike only when reading can't answer something. The user publishes. \
                 Read GitHub (issues, PRs, comments) with the github_* tools."
            }
            Some(_) => {
                "Report this spike's findings (and key files) with add_spike_findings when done."
            }
        }
    }

    fn tool_names(&self) -> Vec<&'static str> {
        match self.spike {
            None => vec![
                "list_drafts",
                "upsert_draft",
                "remove_draft",
                "propose_spike",
                plan_github::SEARCH,
                plan_github::ISSUE,
                plan_github::PULL_REQUEST,
            ],
            Some(_) => vec!["add_spike_findings", "list_drafts"],
        }
    }

    /// The tool definitions for `tools/list`.
    pub fn tools(&self) -> Vec<Value> {
        let list = json!({
            "name": "list_drafts",
            "title": "List drafts",
            "description": "The Plan thread's issue drafts and spikes as JSON: each draft's id (d1, d2...), parent, size, title, labels, blocked_by, order, body, and whether it is published (issue number) or has unpublished changes (dirty). Call it to get current ids, or when the user may have edited drafts by hand: their edits win, build on them.",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false},
            "annotations": {"readOnlyHint": true},
        });
        if self.spike.is_some() {
            return vec![
                json!({
                    "name": "add_spike_findings",
                    "title": "Report spike findings",
                    "description": "Report what this spike found. Call once when done (again to replace). The findings become the 'Spike findings' section of the related draft issue and are kept with the Plan thread; listed files are copied there too (the spike's worktree is thrown away). Marks the spike done.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "findings": {
                                "type": "string",
                                "description": "Markdown for an engineer building the real thing: the answer first, then evidence (commands, key output), gotchas and the recommended approach. Under about a page. No top-level heading: it goes under '## Spike findings'."
                            },
                            "files": {
                                "type": "array",
                                "items": {"type": "string"},
                                "description": "Key artifacts to keep (API dumps, captured responses, decompiled signatures, a proof-of-concept script): paths relative to the current directory (the spike's worktree), inside it, at most 5 MB each."
                            }
                        },
                        "required": ["findings"],
                        "additionalProperties": false
                    }
                }),
                list,
            ];
        }
        let mut tools = vec![
            list,
            json!({
                "name": "upsert_draft",
                "title": "Create or update a draft",
                "description": "Create an issue draft (omit id) or update one (pass its id); returns the id. The user sees drafts live beside the chat, so call this as soon as an issue has a title and size, and again as each part firms up. On update, fields you omit keep their value. Nothing goes to GitHub until the user publishes. Body templates: note = short description (+ repro steps for bugs) + '**Done when:**' line; feature = ## Why / ## Approach (real files and functions) / ## Tasks (- [ ] checklist) / ## Done when / ## Out of scope / ## Open questions; epic = ## Goal / ## Why / ## Pieces (children in order as #d<n>) / ## Out of scope, with each piece its own child draft. Refer to other drafts as #d<n> (renumbered on publish). Never write a 'Blocked by' line: set blocked_by instead.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "id": {"type": "string", "description": "The draft to update (d1, d2...). Omit to create a new draft."},
                        "parent": {"type": ["string", "null"], "description": "The epic draft this one is a piece of (its id). null makes it top-level."},
                        "size": {"type": "string", "enum": ["note", "feature", "epic"], "description": "note: one obvious change, no design decisions. feature: needs a spec, one session and one merge. epic: several pieces each mergeable on their own (they become child drafts). Required when creating."},
                        "title": {"type": "string", "description": "Issue title: short, specific, imperative ('Add dark mode to the settings page'). Required when creating."},
                        "body": {"type": "string", "description": "Markdown issue body following the template for its size, without the title."},
                        "labels": {"type": "array", "items": {"type": "string"}, "description": "GitHub labels. Defaults by size: note 'enhancement' (pass ['bug'] for a bug fix), feature 'enhancement', epic 'epic'."},
                        "blocked_by": {"type": "array", "items": {"type": "string"}, "description": "Drafts (ids like 'd2') or existing issues ('#12') that must be merged before this one can start. Use it only for real dependencies, usually between children of one epic."},
                        "order": {"type": "integer", "minimum": 0, "description": "Position among its siblings (build order for an epic's children), from 0."}
                    },
                    "additionalProperties": false
                }
            }),
            json!({
                "name": "remove_draft",
                "title": "Remove a draft",
                "description": "Delete a draft (when an idea is dropped or merged into another). Its children become top-level and it is removed from every blocked_by. A published draft's GitHub issue is not touched.",
                "inputSchema": {
                    "type": "object",
                    "properties": {"id": {"type": "string", "description": "The draft id (d1, d2...)."}},
                    "required": ["id"],
                    "additionalProperties": false
                },
                "annotations": {"destructiveHint": true},
            }),
            json!({
                "name": "propose_spike",
                "title": "Propose a spike",
                "description": "Propose a spike: a throwaway experiment by a separate agent with full tools, on a local branch that is never pushed. Use it only when reading the code and searching the web can't answer something the design depends on (an undocumented API to probe, a binary to decompile, behaviour to observe, a prototype to see if an approach works), or when the user asks to spike something. It does NOT start: the user approves or rejects it in the panel. After proposing, tell the user what it will do and wait.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "goal": {"type": "string", "description": "One line: the question it answers."},
                        "plan": {"type": "string", "description": "What it will do, in a few steps (Markdown)."},
                        "draft_id": {"type": "string", "description": "The draft whose 'Spike findings' section it fills, if any."},
                        "time_limit_minutes": {"type": "integer", "minimum": 5, "maximum": 240, "description": "How long it may run (15-60 is typical). Default 30."}
                    },
                    "required": ["goal", "plan"],
                    "additionalProperties": false
                }
            }),
        ];
        tools.extend(plan_github::tools());
        tools
    }

    /// Run a tool: the text for the model, or an error message.
    pub fn call(&self, name: &str, args: &Value) -> Result<String, String> {
        if !args.is_object() {
            return Err("arguments must be an object".into());
        }
        match name {
            "list_drafts" => self.list_drafts(),
            "upsert_draft" => self.upsert_draft(args),
            "remove_draft" => {
                let id = str_arg(args, "id")?.ok_or("id is required")?;
                let (d, _) = self
                    .store
                    .update(|f| f.remove_draft(&id))
                    .map_err(plan_err)?;
                Ok(format!("Removed {} \"{}\".", d.id, d.title))
            }
            "propose_spike" => self.propose_spike(args),
            "add_spike_findings" => self.add_spike_findings(args),
            n if self.spike.is_none() && plan_github::TOOLS.contains(&n) => {
                plan_github::call(&*self.github, n, args)
            }
            other => Err(format!("unknown tool {other:?}")),
        }
    }

    fn list_drafts(&self) -> Result<String, String> {
        let f = self.store.load().map_err(plan_err)?;
        let drafts: Vec<Value> = order(&f)
            .into_iter()
            .map(|d| {
                let mut v = json!({
                    "id": d.id,
                    "size": size_name(d.size),
                    "title": d.title,
                    "labels": d.labels,
                    "order": d.order,
                    "body": d.body,
                });
                if let Some(p) = &d.parent {
                    v["parent"] = json!(p);
                }
                if !d.blocked_by.is_empty() {
                    v["blocked_by"] = json!(d.blocked_by);
                }
                if let Some(n) = d.issue_number {
                    v["issue"] = json!(n);
                    v["dirty"] = json!(d.dirty);
                }
                v
            })
            .collect();
        let spikes: Vec<Value> = f
            .spikes
            .iter()
            .map(|s| {
                let mut v = json!({
                    "id": s.id,
                    "goal": s.goal,
                    "status": status_name(&s.status),
                });
                if let Some(d) = &s.draft_id {
                    v["draft_id"] = json!(d);
                }
                if let Some(x) = &s.findings {
                    v["findings"] = json!(x);
                }
                v
            })
            .collect();
        if drafts.is_empty() && spikes.is_empty() {
            return Ok("No drafts yet.".into());
        }
        serde_json::to_string_pretty(&json!({"drafts": drafts, "spikes": spikes}))
            .map_err(|e| e.to_string())
    }

    fn upsert_draft(&self, args: &Value) -> Result<String, String> {
        let id = str_arg(args, "id")?.filter(|s| !s.trim().is_empty());
        let size = match str_arg(args, "size")? {
            Some(s) => Some(parse_size(&s)?),
            None => None,
        };
        let title = str_arg(args, "title")?;
        let body = str_arg(args, "body")?;
        let labels = list_arg(args, "labels")?;
        let blocked_by = list_arg(args, "blocked_by")?;
        let order = match args.get("order") {
            None | Some(Value::Null) => None,
            Some(v) => Some(
                v.as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or("order must be a non-negative integer")?,
            ),
        };
        let parent = match args.get("parent") {
            None => None,
            Some(Value::Null) => Some(None),
            Some(Value::String(s)) if s.trim().is_empty() => Some(None),
            Some(Value::String(s)) => Some(Some(s.trim().to_string())),
            Some(_) => return Err("parent must be a draft id or null".into()),
        };
        let ((id, created), _) = self
            .store
            .update(|f| {
                let (mut d, created) = match &id {
                    Some(id) => (
                        f.draft(id)
                            .cloned()
                            .ok_or_else(|| PlanError::NoDraft(id.clone()))?,
                        false,
                    ),
                    None => {
                        let size = size.ok_or_else(|| {
                            PlanError::Invalid("size is required for a new draft".into())
                        })?;
                        let mut d = blank_draft("", size);
                        d.labels = vec![default_label(size).into()];
                        // New drafts go after their siblings.
                        d.order = f
                            .children(parent.clone().flatten().as_deref())
                            .last()
                            .map_or(0, |s| s.order + 1);
                        (d, true)
                    }
                };
                if let Some(s) = size {
                    // A new size swaps the old size's default label for
                    // its own, unless labels were given.
                    let (old, new) = (default_label(d.size), default_label(s));
                    if old != new && labels.is_none() {
                        d.labels.retain(|l| l != old);
                        if !d.labels.iter().any(|l| l == new || l == "bug") || s == DraftSize::Epic
                        {
                            d.labels.insert(0, new.into());
                        }
                    }
                    d.size = s;
                }
                if let Some(t) = &title {
                    d.title = t.clone();
                }
                if let Some(b) = &body {
                    d.body = b.clone();
                }
                if let Some(l) = &labels {
                    d.labels = l.clone();
                }
                if let Some(b) = &blocked_by {
                    d.blocked_by = b.clone();
                }
                if let Some(o) = order {
                    d.order = o;
                }
                if let Some(p) = &parent {
                    d.parent = p.clone();
                }
                for b in &d.blocked_by {
                    if !b.starts_with('#') && f.draft(b).is_none() {
                        return Err(PlanError::NoDraft(b.clone()));
                    }
                }
                Ok((f.upsert_draft(d)?, created))
            })
            .map_err(plan_err)?;
        Ok(if created {
            format!("Created draft {id}.")
        } else {
            format!("Updated draft {id}.")
        })
    }

    fn propose_spike(&self, args: &Value) -> Result<String, String> {
        let goal = str_arg(args, "goal")?.ok_or("goal is required")?;
        let plan = str_arg(args, "plan")?.ok_or("plan is required")?;
        let draft = str_arg(args, "draft_id")?.filter(|s| !s.trim().is_empty());
        let minutes = match args.get("time_limit_minutes") {
            None | Some(Value::Null) => 30,
            Some(v) => v
                .as_u64()
                .ok_or("time_limit_minutes must be a number of minutes")?
                .min(u32::MAX as u64) as u32,
        };
        let (id, state) = self
            .store
            .update(|f| {
                if f.spikes.iter().any(|s| s.status == SpikeStatus::Proposed) {
                    return Err(PlanError::Invalid(
                        "another spike is already waiting for the user's decision; wait for it"
                            .into(),
                    ));
                }
                f.propose_spike(&goal, &plan, draft, minutes)
            })
            .map_err(plan_err)?;
        let limit = state
            .spikes
            .iter()
            .find(|s| s.id == id)
            .map_or(minutes, |s| s.time_limit_minutes);
        Ok(format!(
            "Proposed spike {id} ({limit} min). It has NOT started: the user approves or rejects it in the panel. Tell them briefly what it will do, then wait for their decision before going on with anything that depends on it."
        ))
    }

    fn add_spike_findings(&self, args: &Value) -> Result<String, String> {
        let spike_id = self.spike.as_deref().ok_or("not a spike session")?;
        let findings = str_arg(args, "findings")?
            .filter(|s| !s.trim().is_empty())
            .ok_or("findings is required")?;
        let files = list_arg(args, "files")?.unwrap_or_default();
        if files.len() > MAX_SPIKE_FILES {
            return Err(format!("at most {MAX_SPIKE_FILES} files"));
        }
        // Check every file before copying any.
        let mut sources = Vec::new();
        for f in &files {
            sources.push(self.spike_source(f)?);
        }
        let dir = self.store.spike_dir(spike_id).map_err(plan_err)?;
        let mut kept = Vec::new();
        for src in &sources {
            let name = src
                .file_name()
                .and_then(|n| n.to_str())
                .map(safe_name)
                .unwrap_or_else(|| "file".into());
            let name = unique_name(&name, &kept);
            fs::copy(src, dir.join(&name))
                .map_err(|e| format!("copying {}: {e}", src.display()))?;
            kept.push(name);
        }
        let findings = findings.trim().to_string();
        let ((draft, files), _) = self
            .store
            .update(|f| {
                let s = f.spike_mut(spike_id)?;
                s.findings = Some(findings.clone());
                s.status = SpikeStatus::Done;
                for k in &kept {
                    let rel = format!("{spike_id}/{k}");
                    if !s.files.contains(&rel) {
                        s.files.push(rel);
                    }
                }
                let files = s.files.clone();
                let draft_id = s.draft_id.clone();
                let mut draft = None;
                if let Some(did) = draft_id
                    && let Some(d) = f.draft(&did).cloned()
                {
                    let mut section = findings.clone();
                    if !files.is_empty() {
                        section.push_str("\n\nKept with the Plan thread: ");
                        section.push_str(
                            &files
                                .iter()
                                .map(|f| format!("`{f}`"))
                                .collect::<Vec<_>>()
                                .join(", "),
                        );
                    }
                    let body = body::set_section(
                        &d.body,
                        FINDINGS_HEADING,
                        &section,
                        Some("Open questions"),
                    );
                    f.upsert_draft(IssueDraft { body, ..d })?;
                    draft = Some(did);
                }
                Ok((draft, files))
            })
            .map_err(plan_err)?;
        let mut out = format!("Findings recorded; spike {spike_id} is done.");
        if let Some(d) = draft {
            out.push_str(&format!(
                " They are now the \"{FINDINGS_HEADING}\" section of draft {d}."
            ));
        }
        if !files.is_empty() {
            out.push_str(&format!(" Kept files: {}.", files.join(", ")));
        }
        Ok(out)
    }

    /// A file the spike asked to keep: inside the working directory, a
    /// regular file, not too big.
    fn spike_source(&self, path: &str) -> Result<PathBuf, String> {
        let root = self
            .cwd
            .canonicalize()
            .map_err(|e| format!("working directory: {e}"))?;
        let p = Path::new(path);
        let full = if p.is_absolute() {
            p.to_path_buf()
        } else {
            root.join(p)
        };
        let real = full.canonicalize().map_err(|e| format!("{path}: {e}"))?;
        if !real.starts_with(&root) {
            return Err(format!("{path}: outside the working directory"));
        }
        let meta = fs::metadata(&real).map_err(|e| format!("{path}: {e}"))?;
        if !meta.is_file() {
            return Err(format!("{path}: not a file"));
        }
        if meta.len() > MAX_SPIKE_FILE {
            return Err(format!(
                "{path}: {} MB is over the {} MB limit; keep an excerpt instead",
                meta.len() / (1024 * 1024),
                MAX_SPIKE_FILE / (1024 * 1024)
            ));
        }
        Ok(real)
    }
}

pub(crate) fn ok(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

pub(crate) fn error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn plan_err(e: PlanError) -> String {
    e.to_string()
}

fn str_arg(args: &Value, key: &str) -> Result<Option<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("{key} must be a string")),
    }
}

fn list_arg(args: &Value, key: &str) -> Result<Option<Vec<String>>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| {
                v.as_str()
                    .map(|s| s.trim().to_string())
                    .ok_or_else(|| format!("{key} must be a list of strings"))
            })
            .filter(|r| r.as_ref().map_or(true, |s| !s.is_empty()))
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        // A lone string for a one-item list.
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(Some(vec![s.trim().to_string()])),
        Some(_) => Err(format!("{key} must be a list of strings")),
    }
}

fn parse_size(s: &str) -> Result<DraftSize, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "note" => Ok(DraftSize::Note),
        "feature" => Ok(DraftSize::Feature),
        "epic" => Ok(DraftSize::Epic),
        other => Err(format!(
            "size must be note, feature or epic (not {other:?})"
        )),
    }
}

fn size_name(s: DraftSize) -> &'static str {
    match s {
        DraftSize::Note => "note",
        DraftSize::Feature => "feature",
        DraftSize::Epic => "epic",
    }
}

fn default_label(s: DraftSize) -> &'static str {
    match s {
        DraftSize::Epic => "epic",
        DraftSize::Note | DraftSize::Feature => "enhancement",
    }
}

fn status_name(s: &SpikeStatus) -> String {
    match s {
        SpikeStatus::Proposed => "proposed (waiting for the user)".into(),
        SpikeStatus::Rejected => "rejected".into(),
        SpikeStatus::Running => "running".into(),
        SpikeStatus::Done => "done".into(),
        SpikeStatus::Stopped => "stopped".into(),
        SpikeStatus::Failed { message } => format!("failed: {message}"),
    }
}

/// Drafts as a tree walk: parents, then their children in order.
fn order(f: &PlanFile) -> Vec<&IssueDraft> {
    fn walk<'a>(f: &'a PlanFile, at: Option<&str>, out: &mut Vec<&'a IssueDraft>) {
        for d in f.children(at) {
            if out.iter().any(|o| o.id == d.id) {
                continue;
            }
            out.push(d);
            walk(f, Some(&d.id), out);
        }
    }
    let mut out = Vec::new();
    walk(f, None, &mut out);
    for d in &f.drafts {
        if !out.iter().any(|o| o.id == d.id) {
            out.push(d);
        }
    }
    out
}

/// A file name that is safe in the spike folder.
fn safe_name(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "-_.".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    let s = s.trim_start_matches('.').to_string();
    if s.is_empty() { "file".into() } else { s }
}

/// `name`, or `name-2.ext`... when another file of this report took it
/// (a file of an earlier report is replaced).
fn unique_name(name: &str, taken: &[String]) -> String {
    if !taken.iter().any(|t| t == name) {
        return name.to_string();
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, format!(".{e}")),
        _ => (name, String::new()),
    };
    (2..)
        .map(|n| format!("{stem}-{n}{ext}"))
        .find(|c| !taken.iter().any(|t| t == c))
        .unwrap_or_else(|| name.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(tmp: &Path, spike: Option<&str>) -> Server {
        Server::new(
            &tmp.join("p/threads/t"),
            spike.map(str::to_string),
            tmp.to_path_buf(),
        )
        .unwrap()
    }

    #[test]
    fn upsert_defaults_and_partial_updates() {
        let tmp = tempfile::tempdir().unwrap();
        let s = server(tmp.path(), None);
        assert_eq!(
            s.call("upsert_draft", &json!({"size": "epic", "title": "Big"})),
            Ok("Created draft d1.".into())
        );
        s.call(
            "upsert_draft",
            &json!({"size": "feature", "title": "A", "parent": "d1"}),
        )
        .unwrap();
        s.call(
            "upsert_draft",
            &json!({"size": "note", "title": "B", "parent": "d1", "blocked_by": ["d2"]}),
        )
        .unwrap();
        let f = s.store.load().unwrap();
        assert_eq!(f.draft("d1").unwrap().labels, ["epic"]);
        assert_eq!(f.draft("d2").unwrap().labels, ["enhancement"]);
        assert_eq!(f.draft("d3").unwrap().order, 1, "after its sibling");
        // Only the given fields change.
        s.call("upsert_draft", &json!({"id": "d3", "body": "x"}))
            .unwrap();
        let d3 = s.store.load().unwrap().draft("d3").unwrap().clone();
        assert_eq!((d3.title.as_str(), d3.body.as_str()), ("B", "x"));
        assert_eq!(d3.blocked_by, ["d2"]);
        // A feature that grows into an epic gets the epic label.
        s.call("upsert_draft", &json!({"id": "d2", "size": "epic"}))
            .unwrap();
        assert_eq!(
            s.store.load().unwrap().draft("d2").unwrap().labels,
            ["epic"]
        );
        // Errors are messages.
        assert!(
            s.call("upsert_draft", &json!({"title": "no size"}))
                .is_err()
        );
        assert!(
            s.call("upsert_draft", &json!({"size": "huge", "title": "x"}))
                .unwrap_err()
                .contains("note, feature or epic")
        );
        assert!(
            s.call("upsert_draft", &json!({"id": "d3", "blocked_by": ["d9"]}))
                .is_err()
        );
        assert!(s.call("remove_draft", &json!({"id": "d9"})).is_err());
    }

    #[test]
    fn one_proposed_spike_at_a_time() {
        let tmp = tempfile::tempdir().unwrap();
        let s = server(tmp.path(), None);
        let r = s
            .call("propose_spike", &json!({"goal": "g", "plan": "p"}))
            .unwrap();
        assert!(r.contains("s1") && r.contains("NOT started"), "{r}");
        assert!(
            s.call("propose_spike", &json!({"goal": "g2", "plan": "p"}))
                .unwrap_err()
                .contains("already waiting")
        );
    }

    #[test]
    fn spike_files_must_stay_inside() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        fs::create_dir_all(&work).unwrap();
        fs::write(tmp.path().join("secret"), "x").unwrap();
        let s = Server::new(&tmp.path().join("p/threads/t"), Some("s1".into()), work).unwrap();
        assert!(s.spike_source("../secret").unwrap_err().contains("outside"));
        assert!(s.spike_source("/etc/hostname").is_err());
        assert!(s.spike_source("missing").is_err());
    }

    #[test]
    fn protocol_basics() {
        let tmp = tempfile::tempdir().unwrap();
        let s = server(tmp.path(), None);
        let r = s
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{}}}"#)
            .unwrap();
        assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
        // Revisions it doesn't speak (later, made up, malformed) get the
        // newest it does.
        for asked in ["2026-06-30", "2024-01-01", "latest"] {
            let r = s
                .handle_line(&format!(
                    r#"{{"jsonrpc":"2.0","id":9,"method":"initialize","params":{{"protocolVersion":"{asked}"}}}}"#
                ))
                .unwrap();
            assert_eq!(r["result"]["protocolVersion"], LATEST, "{asked}");
        }
        assert_eq!(r["result"]["capabilities"], json!({"tools": {}}));
        assert!(
            s.handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
                .is_none()
        );
        let r = s
            .handle_line(r#"{"jsonrpc":"2.0","id":"x","method":"server/discover"}"#)
            .unwrap();
        assert_eq!(r["error"]["code"], -32601);
        assert_eq!(r["id"], "x");
        let r = s.handle_line("{nope").unwrap();
        assert_eq!(r["error"]["code"], -32700);
        let r = s
            .handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"add_spike_findings","arguments":{}}}"#)
            .unwrap();
        assert_eq!(r["error"]["code"], -32602, "not a planner tool");
    }
}
