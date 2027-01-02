//! Background jobs: a hard request ([`crate::escalate`]) worked by a
//! bigger model in a one-off `claude -p` of its own (the brain's lean
//! arguments, `--model` Opus or Fable, the same read-only tools through
//! `vibe-jarvis mcp --jobs`). The brain's own process and model never
//! change. When a job ends its result goes back to the brain, which
//! gives the user the gist; the panel lists every job with its whole
//! result ([`vibe_client::jarvis::JobView`]).

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use vibe_client::jarvis::{DebugKind, JobState, JobView, now_ms};
use vibe_proto::ContentBlock;

use crate::brain::{BrainConfig, ContextFn, TurnText};
use crate::escalate::{EscalateArgs, Tier};
use crate::hub::{Hub, clip};

/// What Jarvis says when an Opus job starts.
pub const CHEW: &str = "Let me chew on that, boss.";
/// What Jarvis asks when he offers Fable.
pub const FABLE_ASK: &str = "That's a Fable-size job, boss. Want it?";
/// What Jarvis says when the user asked for Fable and it starts.
pub const FABLE_ON: &str = "Fable's on it, boss. I'll tell you when it's done.";

/// A job's whole system prompt.
pub const JOB_PROMPT: &str = "\
You are working one background job for Jarvis, the user's assistant for Vibe IDE (it runs coding \
agents, Claude Code sessions, in projects on the user's hosts). The request was too hard for a \
quick answer, so it came to you. You have the same read-only vibe-jarvis tools Jarvis has: hosts, \
projects, sessions, a session's last answer, a host's load. You can't change anything.

Work it through properly: look things up with the tools rather than guessing, and never make up \
sessions, projects or numbers. Start your answer with the gist, two or three sentences that can be \
read aloud; then, after a blank line, the full answer. Plain text, no tables.";

/// How jobs run.
#[derive(Debug, Clone)]
pub struct JobsConfig {
    /// Their folder (their system prompt and MCP config files).
    pub work_dir: PathBuf,
    /// This executable and the pipe, for `vibe-jarvis mcp --jobs`.
    pub mcp: Option<(PathBuf, PathBuf)>,
    /// Longest a job may run.
    pub timeout: Duration,
    /// More arguments (tests).
    pub extra_args: Vec<String>,
    /// Finished jobs kept in the list.
    pub keep: usize,
}

impl JobsConfig {
    /// Jobs next to the brain: `<brain work dir>/jobs`, its MCP server and
    /// extra arguments.
    pub fn from_brain(brain: &BrainConfig) -> Self {
        Self {
            work_dir: brain.work_dir.join("jobs"),
            mcp: brain.mcp.clone(),
            timeout: Duration::from_secs(30 * 60),
            extra_args: brain.extra_args.clone(),
            keep: 30,
        }
    }

    /// `claude`'s arguments for a job on `model`.
    pub fn args(&self, model: &str) -> Vec<String> {
        crate::brain::lean_args(
            model,
            &self.work_dir,
            &crate::tools::job_names(),
            &self.extra_args,
        )
    }

    fn write_files(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.work_dir)?;
        std::fs::write(self.work_dir.join("system-prompt.md"), JOB_PROMPT)?;
        let mcp = crate::brain::mcp_config(self.mcp.as_ref(), &["--jobs"]);
        std::fs::write(
            self.work_dir.join("mcp.json"),
            serde_json::to_vec_pretty(&mcp).map_err(std::io::Error::other)?,
        )
    }
}

/// Asks the brain something, for a job's result (the brain's
/// [`crate::brain::Brain::ask`]).
pub type AskFn = Arc<
    dyn Fn(
            String,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<crate::brain::Reply, String>> + Send>,
        > + Send
        + Sync,
>;

pub struct Jobs {
    cfg: JobsConfig,
    hub: Arc<Hub>,
    /// The `claude` to run (the brain's).
    claude: Arc<dyn Fn() -> PathBuf + Send + Sync>,
    context: ContextFn,
    /// Results back to the brain.
    ask_brain: AskFn,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    next: u64,
    /// Oldest first.
    jobs: Vec<JobView>,
    /// What Jarvis must say for the escalations of the question being
    /// answered ([`Jobs::take_turn_lines`]).
    turn_lines: Vec<String>,
    /// The one question waiting for the user's yes.
    pending: Option<Pending>,
}

/// What a yes would do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ask {
    /// Start an offered (Fable) job.
    Start,
    /// Run a failed job again.
    Retry,
}

#[derive(Debug, Clone)]
struct Pending {
    job: String,
    ask: Ask,
    at: Instant,
}

/// How long an offer waits for its yes.
pub const OFFER_TTL: Duration = Duration::from_secs(10 * 60);

impl Jobs {
    pub fn new(
        cfg: JobsConfig,
        hub: Arc<Hub>,
        claude: Arc<dyn Fn() -> PathBuf + Send + Sync>,
        context: ContextFn,
        ask_brain: AskFn,
    ) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            hub,
            claude,
            context,
            ask_brain,
            inner: Mutex::new(Inner::default()),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn config(&self) -> &JobsConfig {
        &self.cfg
    }

    /// Every job, oldest first.
    pub fn list(&self) -> Vec<JobView> {
        self.lock().jobs.clone()
    }

    pub fn get(&self, id: &str) -> Option<JobView> {
        self.lock().jobs.iter().find(|j| j.id == id).cloned()
    }

    /// The panel's copy follows.
    fn publish(&self) {
        let jobs = self.list();
        self.hub.update_status(|s| s.jobs = jobs);
    }

    fn update(&self, id: &str, f: impl FnOnce(&mut JobView)) -> Option<JobView> {
        let out = {
            let mut inner = self.lock();
            let job = inner.jobs.iter_mut().find(|j| j.id == id)?;
            f(job);
            job.clone()
        };
        self.publish();
        Some(out)
    }

    /// What Jarvis has to say about the escalations made while the
    /// current question was answered (taken).
    pub fn take_turn_lines(&self) -> Vec<String> {
        std::mem::take(&mut self.lock().turn_lines)
    }

    fn turn_line(&self, line: &str) {
        let mut inner = self.lock();
        if !inner.turn_lines.iter().any(|l| l == line) {
            inner.turn_lines.push(line.to_string());
        }
    }

    /// A new job (not started), listed.
    fn add(&self, tier: Tier, request: &str, reason: &str) -> JobView {
        let job = {
            let mut inner = self.lock();
            inner.next += 1;
            let job = JobView {
                id: format!("j{}", inner.next),
                title: title_of(request),
                state: JobState::Offered,
                tier: tier.name().into(),
                model: tier.model().unwrap_or_default().into(),
                request: request.to_string(),
                reason: reason.to_string(),
                ..Default::default()
            };
            inner.jobs.push(job.clone());
            // Drop the oldest finished ones past the limit.
            let keep = self.cfg.keep.max(1);
            while inner.jobs.len() > keep {
                match inner
                    .jobs
                    .iter()
                    .position(|j| !matches!(j.state, JobState::Running))
                {
                    Some(i) if inner.jobs[i].id != job.id => {
                        inner.jobs.remove(i);
                    }
                    _ => break,
                }
            }
            job
        };
        self.publish();
        self.hub.debug(
            DebugKind::Brain,
            &format!("job {} ({})", job.id, job.tier),
            &format!(
                "{}\nreason: {}\nrubric: {}",
                job.request,
                job.reason,
                crate::escalate::score(&job.request).summary()
            ),
        );
        job
    }

    /// The `escalate` tool: the brain hands over a hard request. Its
    /// result tells the brain what happened and what to say. A Fable job
    /// is only offered, unless `asked`: the user's own words asked for
    /// Fable ([`crate::authorize`]), and it starts at once.
    pub fn escalate(self: &Arc<Self>, args: EscalateArgs, asked: bool) -> String {
        match args.tier {
            Tier::Fable if asked => {
                let job = self.add(Tier::Fable, &args.request, &args.reason);
                self.start(&job.id);
                self.turn_line(FABLE_ON);
                format!(
                    "Started job {} on Fable ({}): the user asked for Fable. Tell the user: \
                     \"{FABLE_ON}\" and nothing more about it: the job's gist comes back to you \
                     in a <job-result> when it's done.",
                    job.id, job.model
                )
            }
            Tier::Opus => {
                let job = self.add(Tier::Opus, &args.request, &args.reason);
                self.start(&job.id);
                self.turn_line(CHEW);
                format!(
                    "Started job {} on Opus ({}). Tell the user: \"{CHEW}\" and nothing more about \
                     it: the job's gist comes back to you in a <job-result> when it's done.",
                    job.id, job.model
                )
            }
            Tier::Fable => {
                let job = self.add(Tier::Fable, &args.request, &args.reason);
                self.offer(&job.id, Ask::Start);
                self.turn_line(FABLE_ASK);
                format!(
                    "Offered Fable as job {}: it has NOT started. Ask the user: \"{FABLE_ASK}\" \
                     Only the user's yes starts it (the app hears it, not you): don't call \
                     escalate again to push it through.",
                    job.id
                )
            }
            Tier::Sonnet => "Answer Sonnet-tier requests yourself.".into(),
        }
    }

    /// Ask the user's yes for job `id` (the one question waiting: an older
    /// one lapses).
    fn offer(&self, id: &str, ask: Ask) {
        let old = self.lock().pending.replace(Pending {
            job: id.to_string(),
            ask,
            at: Instant::now(),
        });
        if let Some(old) = old {
            self.lapse(old, "another question came up");
        }
        self.update(id, |j| j.awaiting_yes = true);
        self.hub.debug(
            DebugKind::Brain,
            &format!("job {id}: waiting for the user's yes"),
            match ask {
                Ask::Start => "to start",
                Ask::Retry => "to retry",
            },
        );
    }

    /// A question nobody said yes to: an offer is declined, a retry isn't
    /// asked about any more.
    fn lapse(&self, p: Pending, why: &str) {
        self.update(&p.job, |j| {
            j.awaiting_yes = false;
            if p.ask == Ask::Start && j.state == JobState::Offered {
                j.state = JobState::Declined;
            }
        });
        self.hub
            .debug(DebugKind::Brain, &format!("job {}: no yes", p.job), why);
    }

    /// The job waiting for a yes, if any.
    pub fn pending(&self) -> Option<String> {
        self.lock().pending.as_ref().map(|p| p.job.clone())
    }

    /// When the question waiting for a yes was asked (none waiting:
    /// `None`). The app compares it with the last "do it" read-back
    /// ([`crate::gate::Gate::latest_hold`]): an answer is about the newer.
    pub fn offer_at(&self) -> Option<Instant> {
        self.lock().pending.as_ref().map(|p| p.at)
    }

    /// The user said `text`: when Jarvis is waiting for a yes, this is the
    /// answer. A yes starts (or retries) the job, a no drops it; either way
    /// the reply is what Jarvis says (the brain isn't asked). Anything else
    /// lets the question lapse (a later "yes" can't start it) and goes to
    /// the brain (`None`).
    ///
    /// This is the Fable gate: a Fable job Jarvis offered himself starts
    /// only here (one the user asked for in so many words starts at once,
    /// [`Jobs::escalate`]), and every retry he offers comes through here
    /// too.
    pub fn answer(self: &Arc<Self>, text: &str) -> Option<String> {
        let p = self.lock().pending.take()?;
        if p.at.elapsed() > OFFER_TTL {
            self.lapse(p, "the offer timed out");
            return None;
        }
        let job = self.get(&p.job)?;
        // "Try again" answers "want me to try again?" too.
        let retry = p.ask == Ask::Retry && crate::authorize::is_retry(text) && !text.contains('?');
        if crate::escalate::is_yes(text) || retry {
            self.hub.debug(
                DebugKind::Brain,
                &format!("job {}: yes heard", job.id),
                text,
            );
            self.start(&job.id);
            return Some(match p.ask {
                Ask::Start => format!("{} it is, boss. I'll tell you when it's done.", job.tier),
                Ask::Retry if job.tier == Tier::Opus.name() => {
                    format!("Trying again. {CHEW}")
                }
                Ask::Retry => format!("Trying {} again, boss.", job.tier),
            });
        }
        if crate::escalate::is_no(text) {
            self.lapse(p, "the user said no");
            return Some("Alright, boss, I'll leave it.".into());
        }
        self.lapse(p, "the user moved on");
        None
    }

    /// Run job `id` (again): a new attempt in the background.
    fn start(self: &Arc<Self>, id: &str) {
        let Some(job) = self.update(id, |j| {
            j.state = JobState::Running;
            j.attempts += 1;
            j.started_ms = now_ms();
            j.finished_ms = 0;
            j.error.clear();
            j.result.clear();
            j.awaiting_yes = false;
        }) else {
            return;
        };
        let me = Arc::clone(self);
        tokio::spawn(async move {
            let outcome = me.run_claude(&job).await;
            match outcome {
                Ok(text) => {
                    let job = me.update(&job.id, |j| {
                        j.state = JobState::Done;
                        j.finished_ms = now_ms();
                        j.result = text;
                    });
                    if let Some(job) = job {
                        me.hub.debug(
                            DebugKind::Brain,
                            &format!("job {} done", job.id),
                            &job.result,
                        );
                        me.report_done(&job).await;
                    }
                }
                Err(why) => {
                    let job = me.update(&job.id, |j| {
                        j.state = JobState::Failed;
                        j.finished_ms = now_ms();
                        j.error = why.clone();
                    });
                    if let Some(job) = job {
                        me.hub
                            .debug(DebugKind::Brain, &format!("job {} failed", job.id), &why);
                        me.report_failed(&job);
                    }
                }
            }
        });
    }

    /// One attempt of `job`: its answer, or why it failed.
    async fn run_claude(&self, job: &JobView) -> Result<String, String> {
        self.cfg
            .write_files()
            .map_err(|e| format!("couldn't write the job's files: {e}"))?;
        let claude = (self.claude)();
        let args = self.cfg.args(&job.model);
        let mut cmd = Command::new(&claude);
        cmd.args(&args)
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
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("couldn't start {}: {e}", claude.display()))?;
        log::info!(
            "job {}: started {} (pid {:?}, {})",
            job.id,
            claude.display(),
            child.id(),
            job.model
        );
        self.hub.debug(
            DebugKind::Brain,
            &format!("job {} started", job.id),
            &format!("{} {}", claude.display(), args.join(" ")),
        );
        let mut stdin = child.stdin.take().expect("piped");
        let stdout = child.stdout.take().expect("piped");
        let stderr = child.stderr.take().expect("piped");
        let tail = Arc::new(Mutex::new(Vec::<String>::new()));
        let kept = Arc::clone(&tail);
        let id = job.id.clone();
        tokio::spawn(async move {
            let mut r = BufReader::new(stderr).lines();
            while let Ok(Some(l)) = r.next_line().await {
                log::warn!("job {id} stderr: {l}");
                let mut k = kept.lock().unwrap_or_else(|e| e.into_inner());
                if k.len() == 12 {
                    k.remove(0);
                }
                k.push(l);
            }
        });
        let prompt = job_prompt(&(self.context)(), job);
        let line = vibe_agent::chat::user_message_line(&[ContentBlock::Text(prompt)], |_| {
            Err("no files".into())
        })?;
        let write = async {
            stdin.write_all(line.as_bytes()).await?;
            stdin.write_all(b"\n").await?;
            stdin.flush().await
        };
        write.await.map_err(|e| format!("writing to claude: {e}"))?;
        // One question: closing stdin ends the process after it.
        drop(stdin);
        let read = async {
            let mut lines = BufReader::new(stdout).lines();
            let mut parser = vibe_agent::chat::StreamParser::new();
            let mut turn = TurnText::default();
            while let Ok(Some(line)) = lines.next_line().await {
                let (events, info) = parser.feed(&line);
                for ev in events {
                    turn.take(ev);
                }
                if info.result {
                    let v: serde_json::Value =
                        serde_json::from_str(&line).unwrap_or(serde_json::Value::Null);
                    let result_text = v["result"].as_str().unwrap_or_default().to_string();
                    if v["is_error"].as_bool().unwrap_or(false) {
                        let why = if result_text.trim().is_empty() {
                            v["subtype"].as_str().unwrap_or("error").to_string()
                        } else {
                            result_text
                        };
                        return Err(clip(why.trim(), 600));
                    }
                    let text = turn.answer();
                    let text = if text.trim().is_empty() {
                        result_text
                    } else {
                        text
                    };
                    return Ok(text.trim().to_string());
                }
            }
            Err(String::new())
        };
        let out = match tokio::time::timeout(self.cfg.timeout, read).await {
            Err(_) => Err(format!(
                "no answer within {} minutes",
                self.cfg.timeout.as_secs() / 60
            )),
            Ok(Ok(text)) if text.is_empty() => Err("it came back empty".into()),
            Ok(Ok(text)) => Ok(text),
            Ok(Err(why)) if !why.is_empty() => Err(why),
            Ok(Err(_)) => {
                // Closed without a result: it crashed.
                let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .map_or_else(
                        || "claude stopped".to_string(),
                        |s| format!("claude exited ({s})"),
                    );
                tokio::time::sleep(Duration::from_millis(50)).await;
                let tail = tail.lock().unwrap_or_else(|e| e.into_inner()).join("\n");
                Err(clip(
                    &[status, tail]
                        .into_iter()
                        .filter(|s| !s.trim().is_empty())
                        .collect::<Vec<_>>()
                        .join(": "),
                    600,
                ))
            }
        };
        let _ = child.kill().await;
        out
    }

    /// A job is done: its result to the brain, the gist to the user.
    async fn report_done(&self, job: &JobView) {
        match (self.ask_brain)(result_prompt(job)).await {
            // Its spoken part out loud, all of it in the panel.
            Ok(r) if !r.text.trim().is_empty() => self.hub.jarvis_answered(&r.text, &r.spoken),
            Ok(_) | Err(_) => self.hub.jarvis_said(&format!(
                "The {} job's done, boss: {}",
                job.tier,
                crate::ui::lead(&job.result)
            )),
        }
    }

    /// A job failed: say why and ask about retrying. A retry goes through
    /// the same gate as a Fable offer: it runs only on the user's yes to
    /// this question (Fable or Opus alike).
    ///
    /// Said when it's a good time (not over the user's talk, not while
    /// he's held, [`crate::announce`]); the question is asked again then.
    fn report_failed(&self, job: &JobView) {
        self.offer(&job.id, Ask::Retry);
        let mut item = crate::announce::Item::new(
            crate::announce::Kind::JobFailed,
            "",
            &job.id,
            &job.title,
            vibe_client::jarvis::now_ms(),
        );
        item.said = failure_text(job);
        item.job = Some(job.id.clone());
        self.hub.speak_up(item);
    }

    /// Job `id`'s failure was just said (maybe a while after it failed):
    /// its retry question is the one waiting for a yes again.
    pub fn ask_again(&self, id: &str) {
        if self.get(id).is_some_and(|j| j.state == JobState::Failed) {
            self.offer(id, Ask::Retry);
        }
    }
}

/// What Jarvis says when `job` failed: why, and the retry question.
pub fn failure_text(job: &JobView) -> String {
    format!(
        "The {} job on \"{}\" fell over, boss: {}. Want me to try again?",
        job.tier,
        job.title,
        why_text(&job.error)
    )
}

/// A job's error as Jarvis says it: one line, no trailing period.
pub fn why_text(error: &str) -> String {
    let line = error
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("; ");
    let line = line.trim_end_matches(['.', ';', ':', ' ']);
    if line.is_empty() {
        "it stopped without saying why".into()
    } else {
        clip(line, 240)
    }
}

/// `text` with each of `lines` it doesn't already say put in front.
pub fn with_lines(text: &str, lines: &[String]) -> String {
    let lower = text.to_lowercase();
    let missing: Vec<&str> = lines
        .iter()
        .map(|l| l.trim())
        .filter(|l| {
            let key = l.trim_end_matches(['.', '?', '!']).to_lowercase();
            !key.is_empty() && !lower.contains(&key)
        })
        .collect();
    let text = text.trim();
    match (missing.is_empty(), text.is_empty()) {
        (true, _) => text.to_string(),
        (false, true) => missing.join(" "),
        (false, false) => format!("{}\n\n{text}", missing.join(" ")),
    }
}

/// Most jobs listed in the brain's context.
pub const CONTEXT_JOBS: usize = 8;

/// The context snapshot `context` (ending in `</context>`) with the
/// latest jobs in it.
pub fn with_jobs(context: String, jobs: &[JobView]) -> String {
    let shown: Vec<&JobView> = jobs
        .iter()
        .filter(|j| j.state != JobState::Declined)
        .collect();
    if shown.is_empty() {
        return context;
    }
    let Some(head) = context.strip_suffix("</context>") else {
        return context;
    };
    let mut out = head.to_string();
    out.push_str("Background jobs (oldest first):\n");
    for j in shown.iter().skip(shown.len().saturating_sub(CONTEXT_JOBS)) {
        let state = match (j.state, j.awaiting_yes) {
            (JobState::Offered, _) => "offered, waiting for the user's yes".to_string(),
            (JobState::Running, _) => "running".into(),
            (JobState::Done, _) => "done (its gist was given)".into(),
            (JobState::Failed, true) => {
                format!("failed ({}); asked the user whether to retry", j.error)
            }
            (JobState::Failed, false) => format!("failed ({})", j.error),
            (JobState::Declined, _) => continue,
        };
        out.push_str(&format!("- {} ({}) {state}: {}\n", j.id, j.tier, j.title));
    }
    out.push_str("</context>");
    out
}

/// A short title for `request` (its first line, cut).
pub fn title_of(request: &str) -> String {
    let first = request.trim().lines().next().unwrap_or_default().trim();
    match first.char_indices().nth(60) {
        Some((i, _)) => format!("{}…", first[..i].trim_end()),
        None => first.to_string(),
    }
}

/// What a job's `claude` is asked.
pub fn job_prompt(context: &str, job: &JobView) -> String {
    let mut out = format!("{context}\n\n<request>\n{}\n</request>", job.request.trim());
    if !job.reason.trim().is_empty() {
        out.push_str(&format!("\nWhy it came to you: {}", job.reason.trim()));
    }
    out
}

/// What the brain is told when a job is done.
pub fn result_prompt(job: &JobView) -> String {
    format!(
        "<job-result id=\"{}\" model=\"{}\">\nRequest: {}\n\nResult:\n{}\n</job-result>\n\
         Your {} job finished. Tell the user its gist in a sentence or two (they can read the \
         whole result in the Jarvis panel's Jobs tab).",
        job.id,
        job.model,
        job.request.trim(),
        job.result.trim(),
        job.tier
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_and_prompts() {
        assert_eq!(title_of("  why is CI red?\nmore"), "why is CI red?");
        let long = "a".repeat(100);
        assert_eq!(title_of(&long).chars().count(), 61);
        let job = JobView {
            id: "j1".into(),
            tier: "Opus".into(),
            model: "claude-opus-5-5".into(),
            request: "why is CI red?".into(),
            reason: "root cause".into(),
            result: "A flaky test.\n\nDetails.".into(),
            ..Default::default()
        };
        let p = job_prompt("<context>\n</context>", &job);
        assert!(
            p.contains("<request>\nwhy is CI red?\n</request>\nWhy it came to you: root cause")
        );
        let r = result_prompt(&job);
        assert!(
            r.starts_with("<job-result id=\"j1\" model=\"claude-opus-5-5\">"),
            "{r}"
        );
        assert!(r.contains("Result:\nA flaky test."));
    }

    #[test]
    fn failure_words() {
        assert_eq!(
            why_text("Overloaded: try again later."),
            "Overloaded: try again later"
        );
        assert_eq!(
            why_text("claude exited (exit status: 4)\nboom\n"),
            "claude exited (exit status: 4); boom"
        );
        assert_eq!(why_text("  "), "it stopped without saying why");
        let job = JobView {
            tier: "Fable".into(),
            title: "audit".into(),
            error: "Overloaded.".into(),
            ..Default::default()
        };
        assert_eq!(
            failure_text(&job),
            "The Fable job on \"audit\" fell over, boss: Overloaded. Want me to try again?"
        );
    }

    #[test]
    fn job_arguments_use_the_model_and_the_jobs_server() {
        let mut b = BrainConfig::new("claude".into(), "/w".into());
        b.mcp = Some(("/bin/vibe-jarvis".into(), "/tmp/j.sock".into()));
        let cfg = JobsConfig::from_brain(&b);
        let args = cfg.args(crate::escalate::OPUS_MODEL);
        let i = args.iter().position(|a| a == "--model").unwrap();
        assert_eq!(args[i + 1], "claude-opus-5-5");
        let allowed = args
            .iter()
            .find(|a| a.starts_with("--allowedTools="))
            .unwrap();
        assert!(allowed.contains("mcp__vibe-jarvis__list_hosts"));
        assert!(!allowed.contains("escalate"));
        let mcp = crate::brain::mcp_config(cfg.mcp.as_ref(), &["--jobs"]);
        assert_eq!(mcp["mcpServers"]["vibe-jarvis"]["args"][3], "--jobs");
        // The brain stays on its own model.
        assert!(
            b.args()
                .windows(2)
                .any(|w| w[0] == "--model" && w[1] == "sonnet")
        );
    }
}
