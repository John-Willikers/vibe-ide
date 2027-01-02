//! Running a project's run targets by voice ("run Vibe IDE", "run the
//! tests on the server"): the GUI's ▶ Run without the GUI, on whatever
//! host the project is on (`.vibe/run.toml`, see `vibed`'s `runs`).
//!
//! - `list_run_targets`: a project's (or a session's) targets, where each
//!   runs, which one ▶ would pick, and the current run (and, for one
//!   launched here, whether the program still runs and its last output).
//! - `run_target`: starts a target ([`ClientMsg::StartRun`]) and sees it
//!   through: a **client** target is built on its host, then its
//!   artifacts are downloaded here (this PC, where Jarvis runs) and the
//!   first one is launched ([`vibe_launch`], like the GUI's Run view,
//!   into a folder of Jarvis's own); a **server** target runs in its
//!   container (done once its ports answer, or once it ends when it has
//!   none: a test run); a **host** target runs straight on its daemon's
//!   machine, so only on this PC's own host. A build takes minutes: the
//!   call goes on in the background ([`crate::background`]) and Jarvis
//!   speaks up when the program is up (or the build failed).
//! - `stop_run`: stops the program launched here and the run on its host.
//!
//! Both write tools are everyday (the GUI's ▶ and ■ ask nothing either).
//! A program launched here lives in a Job Object ([`vibe_launch::Process`]):
//! it is stopped with everything it started, and when Jarvis quits.

use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use vibe_client::Target;
use vibe_client::jarvis::DebugKind;
use vibe_proto::{ClientMsg, RunInfo, RunPhase, RunPlace, RunProfileInfo, RunScope, ServerMsg};

use crate::actions::{arg, describe, one_session};
use crate::hosts::{HostPool, Slot};
use crate::hub::Hub;
use crate::tools::ToolSpec;

pub const LIST_RUN_TARGETS: &str = "list_run_targets";
pub const RUN_TARGET: &str = "run_target";
pub const STOP_RUN: &str = "stop_run";

/// How often a run's progress is asked for.
pub const POLL: Duration = Duration::from_millis(500);
/// Longest a build may take before `run_target` gives up waiting (the
/// run goes on; the Run view shows it).
pub const BUILD_LIMIT: Duration = Duration::from_secs(90 * 60);
/// How long a server target without ports (tests, a script) is waited
/// for to end.
pub const JOB_LIMIT: Duration = Duration::from_secs(30 * 60);
/// How long a server target's ports get to answer.
pub const PORTS_LIMIT: Duration = Duration::from_secs(10 * 60);
/// How long a program launched here (or a host target) is watched before
/// it counts as up: one that fails at once is reported as failed.
pub const SETTLE: Duration = Duration::from_secs(3);
/// The end of a program's output kept for `list_run_targets`.
pub const TAIL_BYTES: usize = 16 * 1024;
/// The last lines of output quoted in a result.
pub const TAIL_LINES: usize = 15;
/// The output log in a launch's folder (a leading dot: no artifact can be
/// called that, see [`vibe_launch::safe_file_name`]).
pub const OUTPUT_LOG: &str = ".jarvis-output.log";

fn where_args() -> serde_json::Map<String, Value> {
    let mut m = serde_json::Map::new();
    m.insert(
        "project".into(),
        json!({"type": "string", "description": "The project's name or id (its main checkout, as it sits on disk)."}),
    );
    m.insert(
        "host".into(),
        json!({"type": "string", "description": "A host's name or key. Needed when the project is on several hosts."}),
    );
    m.insert(
        "session".into(),
        json!({"type": "string", "description": "Run a session's worktree (its branch) instead of the project's main checkout: its id or title."}),
    );
    m
}

/// The run tools, in the order Claude sees them.
pub fn specs() -> Vec<ToolSpec> {
    let mut run_props = where_args();
    run_props.insert(
        "target".into(),
        json!({"type": "string", "description": "The target's name (from list_run_targets). Leave out for the one used last time, else the first one (what ▶ Run picks)."}),
    );
    vec![
        ToolSpec {
            name: LIST_RUN_TARGETS,
            description: "A project's run targets (its .vibe/run.toml, what Vibe IDE's ▶ Run runs): \
                          each one's name, what it is, and where it runs (built on the host and run \
                          on this PC, in a container on the host, or straight on the host), which one \
                          run_target picks by default, and the current run: building, failed, or \
                          launched here and still running, with its last output.",
            schema: json!({
                "type": "object",
                "properties": where_args(),
                "additionalProperties": false
            }),
            read_only: true,
        },
        ToolSpec {
            name: RUN_TARGET,
            description: "Run one of a project's run targets without the GUI (\"run Vibe IDE\", \"run \
                          the tests\"): it builds on the project's host, and a client target's program \
                          is then downloaded and launched on this PC (the user's own machine); a server \
                          target runs on the host. Replaces that project's current run. A build takes \
                          minutes: it goes on in the background and the result comes back later.",
            schema: json!({
                "type": "object",
                "properties": run_props,
                "additionalProperties": false
            }),
            read_only: false,
        },
        ToolSpec {
            name: STOP_RUN,
            description: "Stop a project's (or session's) run: the program launched on this PC, with \
                          everything it started, and the run on its host.",
            schema: json!({
                "type": "object",
                "properties": where_args(),
                "additionalProperties": false
            }),
            read_only: false,
        },
    ]
}

/// The run tools that act.
pub fn is_run_action(name: &str) -> bool {
    name == RUN_TARGET || name == STOP_RUN
}

/// The read-only run tool.
pub fn is_run_tool(name: &str) -> bool {
    name == LIST_RUN_TARGETS
}

// ---- what runs here ------------------------------------------------------

/// The end of a program's output (escape sequences dropped).
#[derive(Debug, Default)]
pub struct Tail {
    bytes: Vec<u8>,
}

impl Tail {
    pub fn push(&mut self, data: &[u8]) {
        self.bytes.extend_from_slice(data);
        if self.bytes.len() > TAIL_BYTES {
            let cut = self.bytes.len() - TAIL_BYTES;
            self.bytes.drain(..cut);
        }
    }

    /// The last `n` non-empty lines, as text.
    pub fn lines(&self, n: usize) -> String {
        let text = strip_escapes(&String::from_utf8_lossy(&self.bytes));
        let lines: Vec<&str> = text
            .lines()
            .map(str::trim_end)
            .filter(|l| !l.trim().is_empty())
            .collect();
        lines[lines.len().saturating_sub(n)..].join("\n")
    }
}

/// `text` without terminal escape sequences (colours, cursor moves) and
/// carriage returns.
pub fn strip_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.peek() {
                // CSI: parameters up to a final letter.
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC: up to BEL or ESC \.
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {
                    chars.next();
                }
            },
            '\r' => {}
            c => out.push(c),
        }
    }
    out
}

/// A program launched here.
pub struct Launched {
    pub run_id: String,
    pub target: String,
    /// "gui-windows of vibe-ide on the server".
    pub what: String,
    pub program: PathBuf,
    pub process: Arc<vibe_launch::Process>,
    pub output: Arc<Mutex<Tail>>,
    pub started: Instant,
}

/// Where a launched program is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Alive {
    Running,
    /// It exited; what it started runs on (a launcher that opened a game).
    Outlived(Option<i32>),
    Exited(Option<i32>),
}

impl Launched {
    pub fn alive(&self) -> Alive {
        match self.process.try_wait() {
            Ok(None) => Alive::Running,
            Ok(Some(s)) if self.process.tree_alive() => Alive::Outlived(s.code()),
            Ok(Some(s)) => Alive::Exited(s.code()),
            Err(_) => Alive::Exited(None),
        }
    }

    fn name(&self) -> String {
        self.program
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
    }

    /// "vibe-gui.exe is running (pid 42, for 3 minutes)".
    pub fn status(&self) -> String {
        let name = self.name();
        match self.alive() {
            Alive::Running => format!(
                "{name} is running on this PC (pid {}, for {})",
                self.process.id(),
                ago(self.started.elapsed())
            ),
            Alive::Outlived(c) => format!(
                "{name} exited ({}) but what it started still runs on this PC",
                code_text(c)
            ),
            Alive::Exited(c) => format!("{name} exited on this PC ({})", code_text(c)),
        }
    }
}

fn code_text(code: Option<i32>) -> String {
    match code {
        Some(c) => format!("code {c}"),
        None => "killed".into(),
    }
}

fn ago(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s} s"),
        60..3600 => format!("{} min", s / 60),
        _ => format!("{} h {} min", s / 3600, (s % 3600) / 60),
    }
}

/// The programs launched here, by scope, and the target last run in each.
pub struct Runner {
    /// Where launches are downloaded: `<dir>/runs/<run id>/`, and
    /// `last-targets.json`.
    dir: PathBuf,
    launched: Mutex<HashMap<String, Launched>>,
    last: Mutex<HashMap<String, String>>,
}

impl Runner {
    /// Jarvis's own folder for them (never the GUI's: its Run view clears
    /// the copies of runs it didn't start).
    pub fn new(dir: PathBuf) -> Arc<Self> {
        let last = std::fs::read(dir.join("last-targets.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Arc::new(Self {
            dir,
            launched: Mutex::new(HashMap::new()),
            last: Mutex::new(last),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn launched(&self) -> std::sync::MutexGuard<'_, HashMap<String, Launched>> {
        self.launched.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The target last run in scope `key`.
    pub fn last(&self, key: &str) -> Option<String> {
        self.last
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .cloned()
    }

    fn remember(&self, key: &str, target: &str) {
        let map = {
            let mut g = self.last.lock().unwrap_or_else(|e| e.into_inner());
            g.insert(key.to_string(), target.to_string());
            g.clone()
        };
        let _ = std::fs::create_dir_all(&self.dir);
        if let Ok(json) = serde_json::to_vec_pretty(&map) {
            let _ = std::fs::write(self.dir.join("last-targets.json"), json);
        }
    }

    /// The status line of what runs here for `key`, and its last output.
    pub fn local_status(&self, key: &str) -> Option<(String, String, String)> {
        let g = self.launched();
        let l = g.get(key)?;
        let tail = l
            .output
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lines(TAIL_LINES);
        Some((l.run_id.clone(), l.status(), tail))
    }

    /// Kill what runs here for `key`: what it was, if it still ran.
    pub fn kill(&self, key: &str) -> Option<String> {
        let l = self.launched().remove(key)?;
        let was =
            (!matches!(l.alive(), Alive::Exited(_))).then(|| format!("{} ({})", l.name(), l.what));
        l.process.kill();
        was
    }

    /// Kill everything launched here (Jarvis quitting).
    pub fn kill_all(&self) {
        for (_, l) in self.launched().drain() {
            l.process.kill();
        }
    }

    /// Remove earlier launches' folders but `keep` (a running program's
    /// files stay: Windows won't delete them).
    fn sweep(&self, keep: &Path) {
        if let Ok(old) = std::fs::read_dir(self.dir.join("runs")) {
            for e in old.flatten() {
                if e.path() != keep {
                    let _ = std::fs::remove_dir_all(e.path());
                }
            }
        }
    }
}

// ---- which run -----------------------------------------------------------

/// Where a run tool acts: the host, the scope, the runner's key for it,
/// and how it's named in a sentence.
pub struct Scope {
    pub slot: Arc<Slot>,
    pub scope: RunScope,
    pub key: String,
    pub what: String,
}

/// The scope `args` names: a session's worktree, else a project's main
/// checkout.
pub async fn scope_of(pool: &HostPool, args: &Value) -> Result<Scope, String> {
    if let Some(q) = arg(args, "session") {
        let (slot, s) = one_session(pool, q)?;
        let what = format!("session {}", describe(&slot, &s));
        let key = format!("{}/session:{}", slot.spec.key, s.id);
        return Ok(Scope {
            slot,
            scope: RunScope::session(s.id),
            key,
            what,
        });
    }
    let project = arg(args, "project").ok_or("project is required (or a session).")?;
    let place = crate::projects::resolve(pool, project, arg(args, "host")).await?;
    let what = format!("{} on {}", place.project.name, place.slot.label());
    let key = format!("{}/project:{}", place.slot.spec.key, place.project.id);
    Ok(Scope {
        scope: RunScope::project(place.project.id.clone()),
        slot: place.slot,
        key,
        what,
    })
}

/// Whether `slot`'s daemon runs on this machine (its host targets run
/// here).
pub fn is_this_pc(slot: &Slot) -> bool {
    matches!(slot.spec.target, Target::Local { .. })
}

async fn profile(s: &Scope) -> Result<RunProfileInfo, String> {
    match s
        .slot
        .request(ClientMsg::GetRunProfile {
            scope: s.scope.clone(),
        })
        .await?
    {
        ServerMsg::RunProfile(p) => Ok(*p),
        other => Err(format!("unexpected reply: {other:?}")),
    }
}

/// Where a target runs, in words.
pub fn place_text(run_on: RunPlace, host: &str) -> String {
    match run_on {
        RunPlace::Client => format!("built on {host}, then run on this PC"),
        RunPlace::Server => format!("runs on {host}, in a container"),
        RunPlace::Host => format!("runs straight on {host}"),
    }
}

/// Why target `t` can't run from here, if it can't: its own planning
/// error, or a host target on a host that isn't this PC.
pub fn blocked(t: &vibe_proto::RunTargetInfo, this_pc: bool, host: &str) -> Option<String> {
    if let Some(e) = &t.error {
        return Some(e.clone());
    }
    (t.run_on == RunPlace::Host && !this_pc).then(|| {
        format!(
            "it runs straight on its host's own machine, and {host} isn't this PC: only Vibe IDE \
             connected to that machine itself can run it"
        )
    })
}

fn norm(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

/// The target `run_target` runs: the one `asked` names (exactly, else the
/// one whose name contains it), else `last` if it can still run, else the
/// first that can (what ▶ picks).
pub fn choose<'a>(
    profile: &'a RunProfileInfo,
    asked: Option<&str>,
    last: Option<&str>,
    this_pc: bool,
    host: &str,
) -> Result<&'a vibe_proto::RunTargetInfo, String> {
    let names = || {
        profile
            .targets
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let ok = |t: &vibe_proto::RunTargetInfo| blocked(t, this_pc, host).is_none();
    if let Some(q) = asked {
        let n = norm(q);
        let exact: Vec<_> = profile
            .targets
            .iter()
            .filter(|t| norm(&t.name) == n)
            .collect();
        let found = if exact.is_empty() {
            profile
                .targets
                .iter()
                .filter(|t| norm(&t.name).contains(&n))
                .collect()
        } else {
            exact
        };
        return match found.as_slice() {
            [t] => match blocked(t, this_pc, host) {
                Some(why) => Err(format!("Target {} can't run: {why}.", t.name)),
                None => Ok(t),
            },
            [] => Err(format!(
                "No run target called {q:?}. The targets are: {}.",
                names()
            )),
            many => Err(format!(
                "Which target? {q:?} matches {}. Ask the user which one.",
                many.iter()
                    .map(|t| t.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        };
    }
    if let Some(l) = last
        && let Some(t) = profile.targets.iter().find(|t| t.name == l && ok(t))
    {
        return Ok(t);
    }
    profile.targets.iter().find(|t| ok(t)).ok_or_else(|| {
        if profile.targets.is_empty() {
            "It has no run targets (no .vibe/run.toml, and nothing to suggest).".to_string()
        } else {
            format!("None of its run targets can run from here ({}).", names())
        }
    })
}

// ---- the tools -------------------------------------------------------------

/// What the run tools work with.
pub struct Ctx<'a> {
    pub pool: &'a Arc<HostPool>,
    pub runner: &'a Arc<Runner>,
    pub hub: &'a Hub,
}

/// Run tool `name`.
pub async fn run(ctx: &Ctx<'_>, name: &str, args: &Value) -> Result<String, String> {
    match name {
        LIST_RUN_TARGETS => list_run_targets(ctx, args).await,
        RUN_TARGET => run_target(ctx, args).await,
        STOP_RUN => stop_run(ctx, args).await,
        other => Err(format!("unknown tool {other:?}")),
    }
}

async fn current_run(slot: &Slot, scope: &RunScope) -> Result<Option<RunInfo>, String> {
    match slot.request(ClientMsg::ListRuns).await? {
        ServerMsg::Runs(runs) => Ok(runs.into_iter().find(|r| &r.scope == scope)),
        other => Err(format!("unexpected reply: {other:?}")),
    }
}

async fn run_by_id(slot: &Slot, id: &str) -> Result<Option<RunInfo>, String> {
    match slot.request(ClientMsg::ListRuns).await? {
        ServerMsg::Runs(runs) => Ok(runs.into_iter().find(|r| r.id == id)),
        other => Err(format!("unexpected reply: {other:?}")),
    }
}

/// A run's state in words.
pub fn phase_text(r: &RunInfo) -> String {
    match &r.phase {
        RunPhase::Running => match r.run_on {
            RunPlace::Client => "building".into(),
            _ if r.launcher_exit.is_some() => {
                "running (its launcher exited, what it started runs on)".into()
            }
            _ => "running".into(),
        },
        RunPhase::Ready => "built".into(),
        RunPhase::Succeeded => "finished (exit code 0)".into(),
        RunPhase::Failed { code } => format!(
            "failed ({})",
            code.map_or("no exit code".into(), |c| format!("exit code {c}"))
        ),
        RunPhase::Stopped => "stopped".into(),
    }
}

async fn list_run_targets(ctx: &Ctx<'_>, args: &Value) -> Result<String, String> {
    let s = scope_of(ctx.pool, args).await?;
    let p = profile(&s).await?;
    let host = s.slot.label();
    if let Some(why) = &p.disabled {
        return Ok(format!("Runs are off on {host}: {why}"));
    }
    if let Some(e) = &p.error {
        return Ok(format!(
            "The run profile (.vibe/run.toml) of {} is broken: {e}",
            s.what
        ));
    }
    let this_pc = is_this_pc(&s.slot);
    let last = ctx.runner.last(&s.key);
    let default = choose(&p, None, last.as_deref(), this_pc, &host)
        .ok()
        .map(|t| t.name.clone());
    let mut out = format!(
        "Run targets of {}{}{}:\n",
        s.what,
        p.branch
            .as_deref()
            .map(|b| format!(" (main checkout, branch {b})"))
            .unwrap_or_default(),
        if p.detected {
            " (suggested: it has no .vibe/run.toml)"
        } else {
            ""
        }
    );
    if p.targets.is_empty() {
        out.push_str("- none\n");
    }
    for t in &p.targets {
        out.push_str(&format!(
            "- {}: {}; {}",
            t.name,
            t.summary,
            place_text(t.run_on, &host)
        ));
        if default.as_deref() == Some(t.name.as_str()) {
            out.push_str(" [the default]");
        }
        if let Some(why) = blocked(t, this_pc, &host) {
            out.push_str(&format!(" [can't run: {why}]"));
        }
        out.push('\n');
    }
    match current_run(&s.slot, &s.scope).await? {
        Some(r) => {
            out.push_str(&format!(
                "Current run: {}, {} (started {} ago)",
                r.target,
                phase_text(&r),
                ago(Duration::from_secs(
                    (jiff::Timestamp::now().as_second() - r.started_at).max(0) as u64
                ))
            ));
            if let Some(n) = &r.note {
                out.push_str(&format!("; {n}"));
            }
            out.push('\n');
            for port in r.ports.iter().filter(|p| p.ready) {
                out.push_str(&format!(
                    "  port {} is up on {host}'s 127.0.0.1:{}{}\n",
                    port.container, port.host, port.path
                ));
            }
        }
        None => out.push_str("Nothing has run yet.\n"),
    }
    if let Some((run_id, status, tail)) = ctx.runner.local_status(&s.key) {
        out.push_str(&format!("Launched here by me (run {run_id}): {status}.\n"));
        if !tail.is_empty() {
            out.push_str(&format!("Its last output:\n{tail}\n"));
        }
    }
    Ok(out)
}

/// Wait until run `id` on `slot` satisfies `done` (its latest state), for
/// at most `limit`: `Ok((run, false))` when it did, `Ok((run, true))`
/// when the wait ran out.
async fn wait_run(
    slot: &Slot,
    id: &str,
    limit: Duration,
    done: impl Fn(&RunInfo) -> bool,
) -> Result<(RunInfo, bool), String> {
    let start = Instant::now();
    loop {
        let r = run_by_id(slot, id).await?.ok_or_else(|| {
            "The run went away before it was done (another run replaced it, or its session ended)."
                .to_string()
        })?;
        if done(&r) {
            return Ok((r, false));
        }
        if start.elapsed() >= limit {
            return Ok((r, true));
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Why a run ended badly, for the user.
fn ended_badly(r: &RunInfo, what: &str) -> String {
    let mut text = format!(
        "{} of {what} {}",
        r.target,
        match &r.phase {
            RunPhase::Stopped => "was stopped".to_string(),
            _ => phase_text(r),
        }
    );
    if let Some(n) = &r.note {
        text.push_str(&format!(": {n}"));
    }
    text.push_str(". Its build log is in Vibe IDE's Run view for the project.");
    text
}

async fn run_target(ctx: &Ctx<'_>, args: &Value) -> Result<String, String> {
    let s = scope_of(ctx.pool, args).await?;
    let p = profile(&s).await?;
    let host = s.slot.label();
    if let Some(why) = &p.disabled {
        return Err(format!("Runs are off on {host}: {why}"));
    }
    if let Some(e) = &p.error {
        return Err(format!(
            "The run profile (.vibe/run.toml) of {} is broken: {e}",
            s.what
        ));
    }
    let last = ctx.runner.last(&s.key);
    let t = choose(
        &p,
        arg(args, "target"),
        last.as_deref(),
        is_this_pc(&s.slot),
        &host,
    )?
    .clone();
    // Its program here goes, like the Run view's on ▶ again.
    if let Some(was) = ctx.runner.kill(&s.key) {
        ctx.hub.debug(
            DebugKind::Action,
            &format!("run_target: stopped {was} (run again)"),
            "",
        );
    }
    let info = match s
        .slot
        .request(ClientMsg::StartRun {
            scope: s.scope.clone(),
            target: t.name.clone(),
        })
        .await?
    {
        ServerMsg::RunUpdated(info) => info,
        other => return Err(format!("unexpected reply: {other:?}")),
    };
    ctx.runner.remember(&s.key, &t.name);
    ctx.hub.debug(
        DebugKind::Action,
        &format!(
            "run_target: started {} of {} (run {})",
            t.name, s.what, info.id
        ),
        &place_text(t.run_on, &host),
    );
    let others: Vec<&str> = p
        .targets
        .iter()
        .filter(|o| o.name != t.name)
        .map(|o| o.name.as_str())
        .collect();
    let others = if others.is_empty() {
        String::new()
    } else {
        format!(" (Other targets: {}.)", others.join(", "))
    };
    let text = match info.run_on {
        RunPlace::Client => {
            let (r, timed_out) = wait_run(&s.slot, &info.id, BUILD_LIMIT, |r| {
                r.phase != RunPhase::Running
            })
            .await?;
            if timed_out {
                return Err(format!(
                    "{} of {} is still building after {}; I stopped waiting (it goes on).",
                    t.name,
                    s.what,
                    ago(BUILD_LIMIT)
                ));
            }
            if r.phase != RunPhase::Ready {
                return Err(ended_badly(&r, &s.what));
            }
            launch(ctx, &s, &r).await?
        }
        RunPlace::Server if info.ports.is_empty() => {
            let (r, timed_out) = wait_run(&s.slot, &info.id, JOB_LIMIT, |r| {
                r.phase != RunPhase::Running
            })
            .await?;
            match r.phase {
                _ if timed_out => format!(
                    "{} of {} is still running on {host} after {}.",
                    t.name,
                    s.what,
                    ago(JOB_LIMIT)
                ),
                RunPhase::Succeeded => {
                    format!(
                        "{} of {} ran on {host} and finished fine (exit code 0).",
                        t.name, s.what
                    )
                }
                _ => return Err(ended_badly(&r, &s.what)),
            }
        }
        RunPlace::Server => {
            let (r, timed_out) = wait_run(&s.slot, &info.id, PORTS_LIMIT, |r| {
                r.phase != RunPhase::Running || r.ports.iter().all(|p| p.ready)
            })
            .await?;
            if r.phase != RunPhase::Running {
                return Err(ended_badly(&r, &s.what));
            }
            let ports: Vec<String> = r
                .ports
                .iter()
                .map(|p| {
                    format!(
                        "{}{} on {host}'s 127.0.0.1:{}{}",
                        p.label
                            .as_deref()
                            .map(|l| format!("{l}: "))
                            .unwrap_or_default(),
                        p.container,
                        p.host,
                        p.path
                    )
                })
                .collect();
            if timed_out {
                format!(
                    "{} of {} runs on {host}, but its ports aren't answering yet: {}.",
                    t.name,
                    s.what,
                    ports.join(", ")
                )
            } else {
                format!(
                    "{} of {} is up on {host}: {} (Vibe IDE's Run view opens it in the browser).",
                    t.name,
                    s.what,
                    ports.join(", ")
                )
            }
        }
        RunPlace::Host => {
            tokio::time::sleep(SETTLE).await;
            let r = run_by_id(&s.slot, &info.id).await?.unwrap_or(info.clone());
            match r.phase {
                RunPhase::Running => format!("Started {} of {} on {host}.", t.name, s.what),
                RunPhase::Succeeded => {
                    format!("{} of {} ran on {host} and finished fine.", t.name, s.what)
                }
                _ => return Err(ended_badly(&r, &s.what)),
            }
        }
    };
    Ok(format!("{text}{others}"))
}

/// Download built run `r`'s artifacts here and start the first one.
async fn launch(ctx: &Ctx<'_>, s: &Scope, r: &RunInfo) -> Result<String, String> {
    let Some(first) = r.artifacts.first() else {
        return Err(format!(
            "{} of {} built but ships nothing to run (no artifacts).",
            r.target, s.what
        ));
    };
    let client = s
        .slot
        .client()
        .ok_or_else(|| format!("{} isn't connected any more", s.slot.label()))?;
    let dir = vibe_launch::artifact_dir(ctx.runner.dir(), &r.id);
    ctx.runner.sweep(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("can't create {}: {e}", dir.display()))?;
    let total: u64 = r.artifacts.iter().map(|a| a.size).sum();
    ctx.hub.debug(
        DebugKind::Action,
        &format!(
            "run_target: downloading {} file(s), {:.1} MB, of {}",
            r.artifacts.len(),
            total as f64 / 1e6,
            r.target
        ),
        &dir.display().to_string(),
    );
    for (i, a) in r.artifacts.iter().enumerate() {
        let dest = dir.join(vibe_launch::safe_file_name(&a.name));
        vibe_transport::download_artifact(&client, &r.id, i as u32, &a.sha256, &dest, |_, _| {})
            .await
            .map_err(|e| {
                let why = match e {
                    vibe_transport::DownloadError::Transport(t) => vibe_client::error_text(&t),
                    other => other.to_string(),
                };
                format!("Downloading {} failed: {why}", a.name)
            })?;
    }
    let program = dir.join(vibe_launch::safe_file_name(&first.name));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755));
    }
    let output = Arc::new(Mutex::new(Tail::default()));
    let log = std::fs::File::create(dir.join(OUTPUT_LOG))
        .ok()
        .map(Mutex::new);
    let on_output: vibe_launch::OnOutput = {
        let output = Arc::clone(&output);
        Arc::new(move |d: &[u8]| {
            output.lock().unwrap_or_else(|e| e.into_inner()).push(d);
            if let Some(f) = &log {
                let _ = f.lock().unwrap_or_else(|e| e.into_inner()).write_all(d);
            }
        })
    };
    let process = vibe_launch::Process::spawn(&program, &r.args, &dir, on_output)
        .map_err(|e| format!("Couldn't start {}: {e}", first.name))?;
    let process = Arc::new(process);
    ctx.hub.debug(
        DebugKind::Action,
        &format!("run_target: launched {} (pid {})", first.name, process.id()),
        &format!("{} {}", program.display(), r.args.join(" ")),
    );
    let launched = Launched {
        run_id: r.id.clone(),
        target: r.target.clone(),
        what: format!("{} of {}", r.target, s.what),
        program,
        process,
        output: Arc::clone(&output),
        started: Instant::now(),
    };
    let pid = launched.process.id();
    ctx.runner.launched().insert(s.key.clone(), launched);
    // One that fails at once (a missing DLL, a bad flag) is a failure.
    let start = Instant::now();
    while start.elapsed() < SETTLE {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let alive = ctx
            .runner
            .launched()
            .get(&s.key)
            .filter(|l| l.process.id() == pid)
            .map(Launched::alive);
        match alive {
            None => {
                return Err(format!(
                    "{} was stopped right after it started.",
                    first.name
                ));
            }
            Some(Alive::Exited(code)) => {
                let tail = output
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .lines(TAIL_LINES);
                let said = if tail.is_empty() {
                    " It printed nothing.".to_string()
                } else {
                    format!(" Its last output:\n{tail}")
                };
                if code == Some(0) {
                    return Ok(format!(
                        "Built {} of {} and ran {} on this PC; it finished at once (exit code 0).{said}",
                        r.target, s.what, first.name
                    ));
                }
                return Err(format!(
                    "Built {} of {}, but {} exited on this PC right away ({}).{said}",
                    r.target,
                    s.what,
                    first.name,
                    code_text(code)
                ));
            }
            Some(_) => {}
        }
    }
    Ok(format!(
        "Built {} of {} and launched {} on this PC (pid {pid}).",
        r.target, s.what, first.name
    ))
}

async fn stop_run(ctx: &Ctx<'_>, args: &Value) -> Result<String, String> {
    let s = scope_of(ctx.pool, args).await?;
    let mut done = Vec::new();
    if let Some(was) = ctx.runner.kill(&s.key) {
        done.push(format!("stopped {was} on this PC"));
    }
    if let Some(r) = current_run(&s.slot, &s.scope).await?
        && r.phase == RunPhase::Running
    {
        s.slot
            .request(ClientMsg::StopRun {
                scope: s.scope.clone(),
            })
            .await?;
        done.push(format!(
            "stopped the {} run on {}",
            r.target,
            s.slot.label()
        ));
    }
    if done.is_empty() {
        return Ok(format!(
            "Nothing of {} is running: nothing to stop.",
            s.what
        ));
    }
    let mut text = done.join(" and ");
    if let Some(first) = text.get(..1) {
        text = first.to_uppercase() + &text[1..];
    }
    Ok(format!("{text}."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibe_proto::RunTargetInfo;

    fn target(name: &str, on: RunPlace, error: Option<&str>) -> RunTargetInfo {
        RunTargetInfo {
            name: name.into(),
            module: "cargo".into(),
            run_on: on,
            summary: "cargo".into(),
            error: error.map(str::to_string),
        }
    }

    fn profile(targets: Vec<RunTargetInfo>) -> RunProfileInfo {
        RunProfileInfo {
            scope: RunScope::project("p"),
            branch: Some("master".into()),
            targets,
            detected: false,
            error: None,
            disabled: None,
            plugins_from_main: vec![],
            modules: vec![],
        }
    }

    #[test]
    fn the_target_is_the_named_one_then_the_last_then_the_first_runnable() {
        let p = profile(vec![
            target("broken", RunPlace::Server, Some("no image")),
            target("unity", RunPlace::Host, None),
            target("gui-windows", RunPlace::Client, None),
            target("gui-jarvis-windows", RunPlace::Client, None),
            target("test-run-crate", RunPlace::Server, None),
        ]);
        let pick =
            |asked, last, pc| choose(&p, asked, last, pc, "the server").map(|t| t.name.clone());
        // Nothing asked: the first that can run (a host target only on this PC).
        assert_eq!(pick(None, None, false).unwrap(), "gui-windows");
        assert_eq!(pick(None, None, true).unwrap(), "unity");
        // The last one used, while it can still run.
        assert_eq!(
            pick(None, Some("test-run-crate"), false).unwrap(),
            "test-run-crate"
        );
        assert_eq!(pick(None, Some("unity"), false).unwrap(), "gui-windows");
        // Named: exactly (any case, dashes or spaces), else the one containing it.
        assert_eq!(
            pick(Some("GUI Windows"), None, false).unwrap(),
            "gui-windows"
        );
        assert_eq!(
            pick(Some("jarvis"), None, false).unwrap(),
            "gui-jarvis-windows"
        );
        assert_eq!(
            pick(Some("tests"), None, false).unwrap_err(),
            "No run target called \"tests\". The targets are: broken, unity, gui-windows, gui-jarvis-windows, test-run-crate."
        );
        assert!(
            pick(Some("windows"), None, false)
                .unwrap_err()
                .starts_with("Which target?")
        );
        assert!(
            pick(Some("broken"), None, false)
                .unwrap_err()
                .contains("no image")
        );
        assert!(
            pick(Some("unity"), None, false)
                .unwrap_err()
                .contains("the server isn't this PC")
        );
        assert!(
            choose(&profile(vec![]), None, None, false, "x")
                .unwrap_err()
                .contains("no run targets")
        );
    }

    #[test]
    fn the_tail_keeps_the_last_lines_without_escapes() {
        let mut t = Tail::default();
        t.push(b"\x1b[1mone\x1b[0m\r\n\r\ntwo\r\n\x1b]0;title\x07three\n");
        assert_eq!(t.lines(2), "two\nthree");
        assert_eq!(t.lines(9), "one\ntwo\nthree");
        t.push(&vec![b'x'; TAIL_BYTES + 10]);
        assert_eq!(t.lines(5).len(), TAIL_BYTES);
    }

    #[test]
    fn the_tools_are_listed() {
        let names: Vec<&str> = specs().iter().map(|t| t.name).collect();
        assert_eq!(names, [LIST_RUN_TARGETS, RUN_TARGET, STOP_RUN]);
        assert!(
            is_run_action(RUN_TARGET)
                && is_run_action(STOP_RUN)
                && !is_run_action(LIST_RUN_TARGETS)
        );
        assert!(is_run_tool(LIST_RUN_TARGETS));
    }
}
