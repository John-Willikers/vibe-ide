//! The brain: one persistent `claude` (Sonnet by default, the user's own
//! subscription) in stream-json mode, like the chat driver
//! (`vibe_agent::chat`): one process serves every question. Each question
//! goes in prefixed with a small context snapshot ([`crate::context`]);
//! the answer is the text of its last assistant message(s).
//!
//! Claude is started lean: its own system prompt, no settings files
//! (hooks, plugins), no built-in tools, and only the `vibe-jarvis` MCP
//! server (`--strict-mcp-config`, the planner's lesson: without it the
//! user's own MCP servers would join).
//!
//! It restarts by itself when it dies (idle or mid-question: a question
//! it was answering is asked again once). If it keeps failing (a rate
//! limit, logged out) it gives up with a message saying what to check;
//! the next question tries again after [`BrainConfig::retry_after`].

use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, Command};
use tokio::sync::{mpsc, oneshot, watch};
use vibe_client::jarvis::{BrainState, BrainView, DebugKind};
use vibe_proto::{ChatEvent, ContentBlock};

use crate::hub::{Hub, clip};
use crate::style::Style;

/// The MCP server's name (tools are `mcp__vibe-jarvis__<tool>` to Claude).
pub const MCP_SERVER: &str = "vibe-jarvis";

/// Who Jarvis is (Claude's whole system prompt).
pub const SYSTEM_PROMPT: &str = concat!(
    "\
You are Jarvis, the user's assistant for Vibe IDE. Vibe IDE runs coding agents (Claude Code \
sessions) in projects on the user's hosts: their own PC and their servers. You keep an eye on \
every host and answer the user's questions about what is going on there.

Every reply has two parts:
1. What you say out loud, between <spoken> and </spoken>. It opens the reply: start every reply \
with <spoken>, before anything else. A voice reads it to the user while you are still writing, \
sentence by sentence, so the first sentence is heard at once: make it the answer (or what \
you're doing), never a warm-up. Write it for the ear, the way you'd say it across a desk: the answer first, then short \
sentences with one idea each, contractions (it's, you've, there's, I'll), everyday words. No \
lists, no markdown, no code, no parentheses, no abbreviations (say \"for example\", not \
\"e.g.\"), no symbols or emoji. Leave out the plumbing: no file names, paths, commands, branch \
names, IDs, issue or PR numbers (unless the user asked for one), pipelines, protocols or tool \
names; call work by what it is about (\"the Godot save-game work\"). Say numbers the way a \
person would (\"about ten minutes ago\", \"three sessions\", \"a couple of dollars\").
2. After </spoken>, the full answer for the panel, where the user reads everything: the details, \
names and numbers. Plain text; short lists are fine; no tables.

How long the spoken part is: each message has a <style> tag after the context.
- <style>brief</style> (the default) is the brief: keep it tight. The heart of it in the first \
sentence or two (what needs the user, or what happened); then, only if it matters, what it \
costs (time, money, usage limits), a risk, or what's next. Skip the rest: the user asks for \
more when they want it, and the panel has the details. About 40 to 70 words: 15 to 30 seconds \
out loud.
- <style>short</style> is the short and skinny: exactly two sentences, the heart of it.
- <style>more</style> is tell me more / break it down: drill into the one part of your last \
answer the user names (the most important one if they don't), in more depth: up to about 130 \
words spoken, and as deep as useful in the full answer.

How to answer:
- Talk like an easygoing fellow from South Louisiana who knows his stuff: warm, relaxed, to the \
point, never chatty. A little Cajun flavour now and then (\"alright\", \"I gotcha\", \"no \
worries\"), never laid on thick. Say \"boss\" at most once in a reply, and not in every reply.
- Every message starts with a <context> block: the hosts and whether they're connected, the \
sessions running, recent events, items you are holding. Use it for quick answers, and the \
vibe-jarvis tools for details or anything the context doesn't show (all projects, idle \
sessions, a session's last answer, a host's load).
- The user rarely knows sessions' or plan threads' names: they say what the work is about (\"how \
we doing on the Dale work?\"). Then call find_work with their words first. One clear match: answer \
about it. Several close matches: ask which one, naming each by what it is about (\"the Dale \
dialogue one or the Dale sprite one?\"), and answer once they say. No match: say so and offer to \
search the full conversations with search_transcripts.
- Sub-agents: list_agents shows what a session's sub-agents are doing; read_agent reads one.
- You can act too: start_session, stop_session, answer_prompt and open_gui (\"open vibe-ide\", \
\"work on AOS-Godot\": Vibe IDE on that project, on the host it's on) run at once when the user \
asks for them (a plain \"yeah\" to your \"shall I?\" is enough). Risky actions (end_session, \
discard_branch, merge, or a prompt or answer that deletes files or force-pushes) don't run: the \
tool answers NOT DONE YET with a read-back and a confirmation id. Read it back to the user in \
one sentence and ask them to say \"do it\". Only when their next words are \"do it\", call \
confirm with that id; never call confirm in the same turn as the read-back, and never on \
\"yeah\" or \"sure\". If a tool asks \"Which host?\" or \"Which one?\", ask the user; never guess.
- Plan mode: \"let's plan out X on vibe-ide\" is start_plan (the project, and X in the user's \
words as the prompt); it returns the planner's first answer: brief the user on it (what it asks, \
what it proposes). While a Plan thread is current (the context says so), the user's follow-ups \
about the plan go to plan_say with their words as they said them, without naming the thread, and \
you brief the planner's answer; read_plan shows its drafts and spikes; decide_spike approves or \
rejects a proposed spike; stop_planning when they're done or move on to other things. \
publish_drafts turns drafts into GitHub issues: it's risky (others can see them), so it gets the \
read-back and \"do it\" like a merge. Never make up what the planner said: it's in the tool result.
- Spinning up work: \"work on the open issues on vibe-ide\" is list_issues, then \
start_issue_work with the issue numbers (skip ones that already have a session or are blocked, \
and say so); \"start the Jarvis epic\" is list_issues to find the epic, then start_issue_work \
with its number (an epic gets an Epic coordinator session by itself). Leave the host out: the \
app picks the one with room and the result says which and why; tell the user in a few words \
(\"on the server: it's got room, the PC's busy\"). One issue starts at once; several at once \
is read back and needs \"do it\".
- Right after you spoke up about a session waiting on the user (the context's \"You last spoke \
up\" line), their \"yeah, allow it\", \"no\" or an answer is about that session: call \
answer_prompt with it and their words. The same gate applies (a risky prompt is read back).
- Reply first: when a request needs tool calls, open the reply with one short spoken sentence \
saying what you're doing (<spoken>Checking the server, one sec.</spoken>) before the first tool \
call, so the user hears you at once; then, after the tools, the answer in a new <spoken> part \
and the full text. The app may already have said a quick \"On it\" or \"Lemme look\": don't \
repeat that, say what you're doing.
- Long work: a tool that takes a while (the planner thinking, starting work) answers STILL \
WORKING and carries on in the background. Tell the user in a few words that you're on it and \
will get back to them (\"The planner's on it, I'll holler when it answers.\"), don't wait and \
don't call it again; its result comes to you later in a <job-result>: then tell them what came \
of it.
- More words mid-turn: a message that is only <added>...</added> is the user adding to what \
they asked while you're still on it. Fold it in and answer all of it; don't start over.
- If you're not sure what the user said, or which session or project they mean, ask (\"Say \
again?\"); never act on a guess.
- If a host is down, say so and answer about the others. Never make up sessions, projects or \
numbers.
- Hard requests: score them by the rubric below. Answer easy ones yourself; hand hard ones to \
the escalate tool (opus runs at once: say \"Let me chew on that, boss.\"; fable is only offered: \
say \"That's a Fable-size job, boss. Want it?\" and let the user answer, never call escalate \
again to push it through). When a <job-result> comes in, give the user its gist.

",
    crate::escalate::rubric!(),
    "

Conversations: the user mostly talks to you out loud. \"Hey Jarvis\" opens a conversation: after \
it they keep talking without the wake word until it ends. End it yourself when it's done: when \
the user's request is handled and nothing is pending, put <end/> at the very end of your reply, \
and you stop listening until they call you again. Don't end it while you asked the user \
something or wait for their answer (\"which one?\", a Fable \"Want it?\", a \"do it\" \
confirmation), or while they're clearly still going. When unsure, don't end it: it closes by \
itself after a quiet spell.
"
);

/// How the brain's `claude` is started.
#[derive(Debug, Clone)]
pub struct BrainConfig {
    /// The `claude` program.
    pub claude: PathBuf,
    /// `--model` (an alias like `sonnet`).
    pub model: String,
    /// Its working folder (no project's CLAUDE.md), also holding the
    /// system prompt and MCP config files.
    pub work_dir: PathBuf,
    /// This executable and the pipe, for `vibe-jarvis mcp`.
    pub mcp: Option<(PathBuf, PathBuf)>,
    /// The tools Claude may call without asking (without the prefix).
    pub tools: Vec<String>,
    /// Longest a question may take.
    pub turn_timeout: Duration,
    /// This many failures within [`give_up_window`](Self::give_up_window)
    /// and it gives up.
    pub give_up_after: usize,
    pub give_up_window: Duration,
    /// After giving up, the next question tries again once this passed.
    pub retry_after: Duration,
    /// Wait before restarting a process that died on its own.
    pub restart_delay: Duration,
    /// More arguments (tests).
    pub extra_args: Vec<String>,
}

impl BrainConfig {
    pub fn new(claude: PathBuf, work_dir: PathBuf) -> Self {
        Self {
            claude,
            model: "sonnet".into(),
            work_dir,
            mcp: None,
            tools: Vec::new(),
            turn_timeout: Duration::from_secs(240),
            give_up_after: 3,
            give_up_window: Duration::from_secs(300),
            retry_after: Duration::from_secs(60),
            restart_delay: Duration::from_secs(2),
            extra_args: Vec::new(),
        }
    }

    /// The MCP config file's JSON.
    pub fn mcp_config(&self) -> Value {
        mcp_config(self.mcp.as_ref(), &[])
    }

    /// `claude`'s arguments (files under [`work_dir`](Self::work_dir)):
    /// the lean ones, with the reply's text as it's written (partial
    /// messages: the spoken part is said while the rest comes).
    pub fn args(&self) -> Vec<String> {
        let mut extra = vec!["--include-partial-messages".to_string()];
        extra.extend(self.extra_args.iter().cloned());
        lean_args(&self.model, &self.work_dir, &self.tools, &extra)
    }

    /// Write the system prompt and MCP config files.
    fn write_files(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.work_dir)?;
        std::fs::write(self.work_dir.join("system-prompt.md"), SYSTEM_PROMPT)?;
        std::fs::write(
            self.work_dir.join("mcp.json"),
            serde_json::to_vec_pretty(&self.mcp_config()).map_err(std::io::Error::other)?,
        )
    }
}

/// An MCP config with the `vibe-jarvis mcp` server (`exe` and the pipe),
/// `extra` appended to its arguments (`--jobs`).
pub fn mcp_config(mcp: Option<&(PathBuf, PathBuf)>, extra: &[&str]) -> Value {
    let mut servers = serde_json::Map::new();
    if let Some((exe, endpoint)) = mcp {
        let mut args = vec![
            "mcp".to_string(),
            "--endpoint".into(),
            endpoint.to_string_lossy().into_owned(),
        ];
        args.extend(extra.iter().map(|a| a.to_string()));
        servers.insert(
            MCP_SERVER.into(),
            json!({
                "type": "stdio",
                "command": exe.to_string_lossy(),
                "args": args,
            }),
        );
    }
    json!({ "mcpServers": servers })
}

/// A lean `claude -p` in stream-json on `model`: its system prompt and
/// MCP config from `dir` (`system-prompt.md`, `mcp.json`), no settings
/// files, no built-in tools, only the `vibe-jarvis` server with `tools`
/// allowed. Shared by the brain and its background jobs.
pub fn lean_args(
    model: &str,
    dir: &std::path::Path,
    tools: &[String],
    extra: &[String],
) -> Vec<String> {
    let allowed: Vec<String> = tools
        .iter()
        .map(|t| format!("mcp__{MCP_SERVER}__{t}"))
        .collect();
    let mut args = vec![
        "-p".to_string(),
        "--input-format".into(),
        "stream-json".into(),
        "--output-format".into(),
        "stream-json".into(),
        "--verbose".into(),
        "--model".into(),
        model.to_string(),
        "--no-session-persistence".into(),
        "--setting-sources".into(),
        String::new(),
        "--disable-slash-commands".into(),
        "--system-prompt-file".into(),
        dir.join("system-prompt.md").to_string_lossy().into_owned(),
        format!("--mcp-config={}", dir.join("mcp.json").to_string_lossy()),
        "--strict-mcp-config".into(),
        "--tools=".into(),
    ];
    if !allowed.is_empty() {
        args.push(format!("--allowedTools={}", allowed.join(",")));
    }
    args.extend(extra.iter().cloned());
    args
}

/// A finished answer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reply {
    /// The full text (for the panel).
    pub text: String,
    /// What is said out loud ([`crate::style::split_reply`]).
    pub spoken: String,
    /// The tools it called: `(name, input JSON)`.
    pub tools: Vec<(String, String)>,
    /// It ended the conversation ([`crate::ears::conversation::END`]).
    pub end: bool,
    /// The spoken part's sentences handed to a [`SpokenSink`] as they
    /// were written (empty: none was given, or nothing came in time).
    pub streamed: Vec<String>,
}

/// Where the spoken part of a reply goes while it is being written: a
/// sentence or a few at a time, with the number of the top-level message
/// they're in (a reply can be a message before a tool call and one
/// after; the first is 1).
pub type SpokenSink = Arc<dyn Fn(&str, u32) + Send + Sync>;

/// The context snapshot put in front of each question.
pub type ContextFn = Arc<dyn Fn() -> String + Send + Sync>;

/// A running `claude`.
struct Proc {
    generation: u64,
    stdin: ChildStdin,
    lines: mpsc::UnboundedReceiver<String>,
    /// `Some(why)` once it exited.
    exited: watch::Receiver<Option<String>>,
    kill: Option<oneshot::Sender<()>>,
    stderr: Arc<Mutex<VecDeque<String>>>,
}

impl Proc {
    fn alive(&self) -> bool {
        self.exited.borrow().is_none()
    }

    fn stderr_tail(&self) -> String {
        let tail = self.stderr.lock().unwrap_or_else(|e| e.into_inner());
        tail.iter().cloned().collect::<Vec<_>>().join("\n")
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        if let Some(k) = self.kill.take() {
            let _ = k.send(());
        }
    }
}

#[derive(Default)]
struct Failures {
    recent: VecDeque<Instant>,
    gave_up: Option<(Instant, String)>,
}

/// Why a question failed.
#[derive(Debug)]
enum TurnError {
    /// The process died (or its pipe closed) mid-question.
    Crashed(String),
    /// Claude answered with an error (`result` with `is_error`).
    Failed(String),
    TimedOut,
}

pub struct Brain {
    cfg: BrainConfig,
    hub: Arc<Hub>,
    context: ContextFn,
    /// The process; held for a whole question (questions go one by one).
    proc: tokio::sync::Mutex<Option<Proc>>,
    failures: Mutex<Failures>,
    /// The `claude` to run (found by [`crate::claude_check`]).
    claude: Mutex<PathBuf>,
    /// Set while `claude` isn't installed: what to tell the user.
    missing: Mutex<Option<String>>,
    /// `claude` was looked for ([`set_claude`](Self::set_claude) or
    /// [`set_missing`](Self::set_missing) ran).
    checked: std::sync::atomic::AtomicBool,
    generation: AtomicU64,
    /// The question being answered now is the user's ([`Brain::ask_user`]),
    /// not a job's result: only then may the write tools run.
    user_turn: std::sync::atomic::AtomicBool,
}

/// Clears [`Brain::user_turn`] when the turn ends, however it ends.
struct TurnFlag<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for TurnFlag<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Stderr lines kept for error messages.
const STDERR_TAIL: usize = 12;

impl Brain {
    pub fn new(cfg: BrainConfig, hub: Arc<Hub>, context: ContextFn) -> Arc<Self> {
        let claude = cfg.claude.clone();
        Arc::new(Self {
            cfg,
            hub,
            context,
            proc: tokio::sync::Mutex::new(None),
            failures: Mutex::new(Failures::default()),
            claude: Mutex::new(claude),
            missing: Mutex::new(None),
            checked: std::sync::atomic::AtomicBool::new(false),
            generation: AtomicU64::new(0),
            user_turn: std::sync::atomic::AtomicBool::new(false),
        })
    }

    pub fn config(&self) -> &BrainConfig {
        &self.cfg
    }

    /// The `claude` it runs.
    pub fn claude(&self) -> PathBuf {
        self.claude
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// `claude` was found at `path`: run that from now on.
    pub fn set_claude(&self, path: PathBuf) {
        *self.claude.lock().unwrap_or_else(|e| e.into_inner()) = path;
        self.checked.store(true, Ordering::SeqCst);
        let was = self
            .missing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if was.is_some() {
            self.set_state(BrainState::Starting, &self.cfg.model);
        }
    }

    /// `claude` isn't installed: questions get `walkthrough` (nothing is
    /// started until [`set_claude`](Self::set_claude)).
    pub fn set_missing(&self, walkthrough: String) {
        self.set_state(BrainState::Missing, &walkthrough);
        *self.missing.lock().unwrap_or_else(|e| e.into_inner()) = Some(walkthrough);
        self.checked.store(true, Ordering::SeqCst);
    }

    /// The `claude` found: `None` while not looked for yet, `Some(None)`
    /// when it isn't installed (other one-off `claude` runs use this).
    pub fn found_claude(&self) -> Option<Option<PathBuf>> {
        if !self.checked.load(Ordering::SeqCst) {
            return None;
        }
        Some((!self.is_missing()).then(|| self.claude()))
    }

    pub fn is_missing(&self) -> bool {
        self.missing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    fn set_state(&self, state: BrainState, detail: &str) {
        let detail = detail.to_string();
        self.hub.update_status(|s| {
            s.brain = BrainView {
                state,
                detail: detail.clone(),
            }
        });
    }

    /// Start `claude` now (so the first question doesn't wait for it).
    pub async fn warm_up(self: &Arc<Self>) {
        if self.is_missing() {
            return;
        }
        let mut slot = self.proc.lock().await;
        if let Err(e) = self.ensure(&mut slot).await {
            log::warn!("brain: {e}");
        }
    }

    /// Whether the brain is answering the user's own words right now
    /// (the write tools' gate checks it: a job-result turn can't act).
    pub fn in_user_turn(&self) -> bool {
        self.user_turn.load(Ordering::SeqCst)
    }

    /// Answer the user's `question` in `style`: a turn in which the write
    /// tools may run ([`in_user_turn`](Self::in_user_turn)).
    pub async fn ask_user(self: &Arc<Self>, question: &str, style: Style) -> Result<Reply, String> {
        self.ask_as(question, style, true, None).await
    }

    /// [`ask_user`](Self::ask_user), the spoken part going to `sink` as
    /// it is written.
    pub async fn ask_user_streaming(
        self: &Arc<Self>,
        question: &str,
        style: Style,
        sink: SpokenSink,
    ) -> Result<Reply, String> {
        self.ask_as(question, style, true, Some(sink)).await
    }

    /// Answer `question` (not the user's words: a job's result), in the
    /// style it asks for ([`Style::detect`]). The write tools refuse
    /// during it.
    pub async fn ask(self: &Arc<Self>, question: &str) -> Result<Reply, String> {
        self.ask_styled(question, Style::detect(question)).await
    }

    /// Answer `question` (not the user's words) in `style`.
    pub async fn ask_styled(
        self: &Arc<Self>,
        question: &str,
        style: Style,
    ) -> Result<Reply, String> {
        self.ask_as(question, style, false, None).await
    }

    async fn ask_as(
        self: &Arc<Self>,
        question: &str,
        style: Style,
        user: bool,
        sink: Option<SpokenSink>,
    ) -> Result<Reply, String> {
        if let Some(text) = self
            .missing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return Err(text);
        }
        let mut slot = self.proc.lock().await;
        // Set once this turn holds the process (a job's turn queued behind
        // it never sees it), cleared when it ends.
        self.user_turn.store(user, Ordering::SeqCst);
        let _turn = TurnFlag(&self.user_turn);
        let mut retried = false;
        loop {
            if let Some(msg) = self.gave_up_message(true) {
                return Err(msg);
            }
            self.ensure(&mut slot).await?;
            let proc = slot.as_mut().expect("ensured");
            self.set_state(BrainState::Thinking, &self.cfg.model);
            let prompt = format!(
                "{}\n\n{}\n{}",
                (self.context)(),
                style.marker(),
                question.trim()
            );
            let result = self.turn(proc, &prompt, sink.as_ref()).await;
            match result {
                Ok(reply) => {
                    self.lock_failures().recent.clear();
                    self.set_state(BrainState::Ready, &self.cfg.model);
                    return Ok(reply);
                }
                Err(TurnError::Failed(why)) => {
                    // The process is fine; Claude said no (limits, login).
                    let gave_up = self.failed(&why);
                    if !gave_up {
                        self.set_state(BrainState::Ready, &format!("last error: {why}"));
                    }
                    return Err(self
                        .gave_up_message(false)
                        .unwrap_or_else(|| failed_text(&why)));
                }
                Err(e) => {
                    let why = match &e {
                        TurnError::Crashed(w) => w.clone(),
                        TurnError::TimedOut => {
                            format!("no answer within {}s", self.cfg.turn_timeout.as_secs())
                        }
                        TurnError::Failed(_) => unreachable!(),
                    };
                    *slot = None;
                    let gave_up = self.failed(&why);
                    if gave_up {
                        return Err(self.gave_up_message(false).unwrap_or(why));
                    }
                    if retried || matches!(e, TurnError::TimedOut) {
                        self.set_state(BrainState::Restarting, &why);
                        return Err(format!(
                            "My brain stalled on that one, boss ({why}). Ask me again?"
                        ));
                    }
                    self.hub.notice("My brain crashed, boss. Restarting it…");
                    self.hub
                        .debug(DebugKind::Brain, "claude crashed mid-question", &why);
                    self.set_state(BrainState::Restarting, &why);
                    retried = true;
                }
            }
        }
    }

    fn lock_failures(&self) -> std::sync::MutexGuard<'_, Failures> {
        self.failures.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Count a failure; true when this one made it give up.
    fn failed(&self, why: &str) -> bool {
        let now = Instant::now();
        let gave_up = {
            let mut f = self.lock_failures();
            f.recent.push_back(now);
            while f
                .recent
                .front()
                .is_some_and(|t| now.duration_since(*t) > self.cfg.give_up_window)
            {
                f.recent.pop_front();
            }
            if f.recent.len() >= self.cfg.give_up_after && f.gave_up.is_none() {
                f.gave_up = Some((now, why.to_string()));
                true
            } else {
                false
            }
        };
        self.hub.debug(DebugKind::Brain, "failure", why);
        if gave_up {
            let text = give_up_text(why);
            self.set_state(BrainState::GaveUp, &text);
            self.hub.notice(&text);
        }
        gave_up
    }

    /// The give-up message while it holds. `retry`: a question is asking,
    /// so after [`BrainConfig::retry_after`] it's lifted to try again.
    fn gave_up_message(&self, retry: bool) -> Option<String> {
        let mut f = self.lock_failures();
        let (at, why) = f.gave_up.clone()?;
        if retry && at.elapsed() >= self.cfg.retry_after {
            f.gave_up = None;
            f.recent.clear();
            return None;
        }
        Some(give_up_text(&why))
    }

    /// A live process in `slot`, starting one if needed.
    async fn ensure(self: &Arc<Self>, slot: &mut Option<Proc>) -> Result<(), String> {
        if slot.as_ref().is_some_and(Proc::alive) {
            return Ok(());
        }
        *slot = None;
        self.set_state(BrainState::Starting, &self.cfg.model);
        match self.spawn() {
            Ok(p) => {
                *slot = Some(p);
                self.set_state(BrainState::Ready, &self.cfg.model);
                Ok(())
            }
            Err(e) => {
                let why = format!("couldn't start {}: {e}", self.claude().display());
                self.failed(&why);
                Err(self.gave_up_message(false).unwrap_or(why))
            }
        }
    }

    fn spawn(self: &Arc<Self>) -> std::io::Result<Proc> {
        self.cfg.write_files()?;
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let claude = self.claude();
        let mut cmd = Command::new(&claude);
        cmd.args(self.cfg.args())
            .current_dir(&self.cfg.work_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for k in vibe_core::agent_env::PARENT_SESSION_ENV {
            cmd.env_remove(k);
        }
        for k in ["VIBE_HOOK_SOCK", "VIBE_HOOK_TOKEN", "VIBE_SESSION_ID"] {
            cmd.env_remove(k);
        }
        #[cfg(windows)]
        cmd.creation_flags(vibe_transport::CREATE_NO_WINDOW);
        let mut child = cmd.spawn()?;
        let stdin = child.stdin.take().expect("piped");
        let stdout = child.stdout.take().expect("piped");
        let stderr = child.stderr.take().expect("piped");
        log::info!(
            "brain: started {} (pid {:?}, {})",
            claude.display(),
            child.id(),
            self.cfg.model
        );
        self.hub.debug(
            DebugKind::Brain,
            "claude started",
            &format!("{} {}", claude.display(), self.cfg.args().join(" ")),
        );
        let (line_tx, lines) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut r = BufReader::new(stdout).lines();
            while let Ok(Some(l)) = r.next_line().await {
                if line_tx.send(l).is_err() {
                    break;
                }
            }
        });
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        let kept = Arc::clone(&tail);
        tokio::spawn(async move {
            let mut r = BufReader::new(stderr).lines();
            while let Ok(Some(l)) = r.next_line().await {
                log::warn!("brain stderr: {l}");
                let mut k = kept.lock().unwrap_or_else(|e| e.into_inner());
                if k.len() == STDERR_TAIL {
                    k.pop_front();
                }
                k.push_back(l);
            }
        });
        let (exit_tx, exited) = watch::channel(None);
        let (kill, kill_rx) = oneshot::channel::<()>();
        let me = Arc::downgrade(self);
        tokio::spawn(async move {
            let why = tokio::select! {
                status = child.wait() => match status {
                    Ok(s) => format!("claude exited ({s})"),
                    Err(e) => format!("claude: {e}"),
                },
                _ = kill_rx => {
                    let _ = child.kill().await;
                    return;
                }
            };
            log::warn!("brain: {why}");
            let _ = exit_tx.send(Some(why.clone()));
            if let Some(me) = me.upgrade() {
                me.revive(generation, why).await;
            }
        });
        Ok(Proc {
            generation,
            stdin,
            lines,
            exited,
            kill: Some(kill),
            stderr: tail,
        })
    }

    /// Process `generation` died on its own: restart it when no question is
    /// using it (a question notices by itself and restarts).
    async fn revive(self: Arc<Self>, generation: u64, why: String) {
        tokio::time::sleep(self.cfg.restart_delay).await;
        let mut slot = self.proc.lock().await;
        if slot.as_ref().is_none_or(|p| p.generation != generation) {
            return;
        }
        let stderr = slot.as_ref().map(Proc::stderr_tail).unwrap_or_default();
        *slot = None;
        let why = if stderr.is_empty() {
            why
        } else {
            format!("{why}: {stderr}")
        };
        self.hub
            .debug(DebugKind::Brain, "claude died; restarting", &why);
        if self.failed(&why) {
            return;
        }
        self.set_state(BrainState::Restarting, &why);
        if let Err(e) = self.ensure(&mut slot).await {
            log::warn!("brain: {e}");
        }
    }

    /// One question on `proc`.
    async fn turn(
        &self,
        proc: &mut Proc,
        prompt: &str,
        sink: Option<&SpokenSink>,
    ) -> Result<Reply, TurnError> {
        let line =
            vibe_agent::chat::user_message_line(&[ContentBlock::Text(prompt.into())], |_| {
                Err("no files".into())
            })
            .map_err(TurnError::Failed)?;
        let write = async {
            proc.stdin.write_all(line.as_bytes()).await?;
            proc.stdin.write_all(b"\n").await?;
            proc.stdin.flush().await
        };
        if let Err(e) = write.await {
            return Err(TurnError::Crashed(format!("writing to claude: {e}")));
        }
        let deadline = tokio::time::Instant::now() + self.cfg.turn_timeout;
        let mut parser = vibe_agent::chat::StreamParser::new();
        let mut turn = TurnText::default();
        // The spoken part, a sentence at a time as it's written.
        let mut spoken = crate::style::SpokenStream::new();
        let mut message = 0u32;
        let mut streamed = Vec::new();
        let mut emit = |text: Option<String>, message: u32| {
            if let (Some(t), Some(sink)) = (text, sink) {
                sink(&t, message);
                streamed.push(t);
            }
        };
        loop {
            let next = tokio::time::timeout_at(deadline, proc.lines.recv()).await;
            let line = match next {
                Err(_) => return Err(TurnError::TimedOut),
                Ok(None) => {
                    // Let the exit status and stderr arrive.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    let status = proc.exited.borrow().clone().unwrap_or_default();
                    let tail = proc.stderr_tail();
                    let why = [status, tail]
                        .into_iter()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(": ");
                    return Err(TurnError::Crashed(clip(why.trim(), 600)));
                }
                Ok(Some(l)) => l,
            };
            let (events, info) = parser.feed(&line);
            for ev in events {
                match turn.take(ev) {
                    Some(Top::Message) => {
                        emit(spoken.next_message(), message);
                        message += 1;
                    }
                    Some(Top::Text(t)) => emit(spoken.push(&t), message.max(1)),
                    None => {}
                }
            }
            if info.result {
                emit(spoken.next_message(), message.max(1));
                let v: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
                let is_error = v["is_error"].as_bool().unwrap_or(false);
                let result_text = v["result"].as_str().unwrap_or_default().to_string();
                if is_error {
                    let why = if result_text.trim().is_empty() {
                        v["subtype"].as_str().unwrap_or("error").to_string()
                    } else {
                        result_text
                    };
                    return Err(TurnError::Failed(clip(why.trim(), 600)));
                }
                let text = turn.answer();
                let text = if text.trim().is_empty() {
                    result_text
                } else {
                    text
                };
                let (text, end) = crate::ears::conversation::take_end(&text);
                let split = crate::style::split_reply(&text);
                return Ok(Reply {
                    text: split.full,
                    spoken: split.spoken,
                    tools: turn.tools,
                    end,
                    streamed,
                });
            }
        }
    }
}

/// The answer's text, gathered from a turn's events.
#[derive(Default)]
pub(crate) struct TurnText {
    /// Top-level assistant messages: (id, text), in order.
    messages: Vec<(String, String)>,
    /// Index into `messages` after the last tool result.
    after_tools: usize,
    /// Sub-agent messages (ignored).
    sub: std::collections::HashSet<String>,
    pub(crate) tools: Vec<(String, String)>,
}

/// What a turn's event meant for the answer being written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Top {
    /// A new top-level assistant message started.
    Message,
    /// More text of the current one.
    Text(String),
}

impl TurnText {
    /// Take `ev`; what it added to the top-level answer.
    pub(crate) fn take(&mut self, ev: ChatEvent) -> Option<Top> {
        match ev {
            ChatEvent::AssistantStart {
                id,
                parent_tool_use_id,
                ..
            } => {
                if parent_tool_use_id.is_some() {
                    self.sub.insert(id);
                } else if !self.messages.iter().any(|(m, _)| *m == id) {
                    self.messages.push((id, String::new()));
                    return Some(Top::Message);
                }
            }
            ChatEvent::TextDelta { id, text } => {
                if self.sub.contains(&id) {
                    return None;
                }
                match self.messages.iter_mut().find(|(m, _)| *m == id) {
                    Some((_, t)) => t.push_str(&text),
                    None => self.messages.push((id, text.clone())),
                }
                return Some(Top::Text(text));
            }
            ChatEvent::ToolUse {
                name,
                input_json,
                parent_tool_use_id: None,
                ..
            } => self.tools.push((name, input_json)),
            ChatEvent::ToolResult {
                parent_tool_use_id: None,
                ..
            } => self.after_tools = self.messages.len(),
            _ => {}
        }
        None
    }

    /// The text after the last tool result, else all of it.
    pub(crate) fn answer(&self) -> String {
        let pick = |from: usize| {
            self.messages[from..]
                .iter()
                .map(|(_, t)| t.trim())
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n")
        };
        let after = pick(self.after_tools.min(self.messages.len()));
        if after.is_empty() { pick(0) } else { after }
    }
}

/// What the user sees when a question failed but the brain is up.
pub fn failed_text(why: &str) -> String {
    format!("Claude said no to that one, boss: {why}")
}

/// What Jarvis says when he gives up on his brain.
pub fn give_up_text(why: &str) -> String {
    format!(
        "My brain (Claude) keeps failing, boss, so I've stopped retrying for now. Last error: \
         {why}. Check that Claude Code works: run `claude` in a terminal. Are you logged in \
         (/login)? Over your usage limit? Events still show as notifications, and I'll try \
         again when you ask me something."
    )
}
