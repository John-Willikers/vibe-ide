//! Schedules: recurring jobs on the daemon host (the Schedules tab).
//!
//! The daemon owns every schedule and every run of one:
//!
//! - **Store** ([`Store`]): `<state>/schedules/<id>.toml` per schedule, and
//!   its runs as `<state>/schedules/runs/<id>/<run id>.json`, the last
//!   [`KEEP_RUNS`] kept.
//! - **Firing**: the OS scheduler (cron, Task Scheduler: other modules)
//!   runs `vibed schedule fire <id>`, which connects to the daemon
//!   (starting it if needed) and sends `RunScheduleNow`; the GUI's "Run
//!   now" sends the same request. So every run happens here, and is pushed
//!   live to the connected clients ([`Schedules::fire`]).
//! - **Jobs**: a shell job runs `$SHELL -c <command>` (`cmd.exe /C` on
//!   Windows) with the agent PATH, so cron's bare environment doesn't
//!   matter; a Claude prompt job is a headless `claude -p` (the prompt on
//!   stdin) in the project's checkout or the home folder, with the user's
//!   settings and MCP servers (a news digest needs web tools). Every run
//!   has a timeout (the schedule's, default 30 min), output is capped at
//!   [`schedule_jobs::MAX_OUTPUT`](crate::schedule_jobs::MAX_OUTPUT), and
//!   a schedule fired while its last run is still going gets a `Skipped`
//!   run instead of a second one.
//! - **Pages**: a Claude prompt job with `html` on asks for a page-kit
//!   fragment ([`vibe_page::prompt_instructions`]); a succeeded run whose
//!   answer holds one keeps just the fragment, as
//!   [`OutputFormat::Html`] ([`page_output`]). A fragment is never cut:
//!   an answer over the output cap stays text.
//! - **Session and issue jobs** leave something to pick up:
//!   `StartSession` starts a Vibe session in the project the way
//!   `CreateSession` does (the run records its id, and it is announced at
//!   once); `FileIssues` is a `claude -p` in the project's checkout with
//!   the `vibed schedule-issues-mcp` tool server
//!   ([`crate::schedule_issues_mcp`]), which files GitHub issues through
//!   the project's GitHub connector; the run records them.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::broadcast;
use vibe_core::{ProjectManager, SessionManager};
use vibe_proto::{
    ErrorCode, ForeignSchedule, Job, OutputFormat, Schedule, ScheduleInfo, ScheduleRun,
    ScheduleRunStatus, ScheduleTrigger, SchedulerStatus,
};

use crate::agents::EditError;
use crate::schedule_jobs::{self, Outcome, Spec};
use crate::server::Push;

#[cfg(unix)]
pub mod cron;
pub mod taskschd;

/// The host's scheduler, which fires the schedules when neither the GUI
/// nor `vibed` is running (by running `vibed schedule fire <id>`): cron on
/// Linux ([`cron::Cron`]), Task Scheduler on Windows.
pub trait SchedulerBackend: Send + Sync {
    /// `cron`, `Task Scheduler`: [`SchedulerStatus::backend`].
    fn name(&self) -> &'static str;
    /// Make the host's scheduler fire exactly the enabled ones of
    /// `schedules` (all of the daemon's), each on its cadence.
    fn sync(&self, schedules: &[Schedule]) -> Result<(), String>;
    /// The host's other scheduled jobs, for the read-only "Other cron
    /// jobs" list.
    fn foreign_entries(&self) -> Vec<ForeignSchedule>;
    /// Whether anything keeps the scheduler from firing (the last sync's
    /// failure aside: [`Schedules`] adds that).
    fn status(&self) -> SchedulerStatus;
}

/// `VIBED_SCHEDULER=cron` makes `vibed serve` sync its schedules into the
/// host's scheduler whatever its state dir; `off` never does. Unset: only
/// the daemon in the default state dir (`~/.vibe`) does, so tests and
/// scripts running the real binary in a temp dir never touch the user's
/// crontab.
pub const SCHEDULER_ENV: &str = "VIBED_SCHEDULER";

/// The host scheduler `vibed serve` in `state_dir` syncs into (see
/// [`SCHEDULER_ENV`]; `default_dir`: it is the default state dir).
pub fn os_backend(state_dir: &Path, default_dir: bool) -> Option<Arc<dyn SchedulerBackend>> {
    let wanted = std::env::var(SCHEDULER_ENV).map(|v| v.trim().to_ascii_lowercase());
    let on = match wanted.as_deref() {
        Ok("off" | "0" | "false" | "no" | "none") => false,
        Ok("") | Err(_) => default_dir,
        Ok(_) => true,
    };
    if !on {
        return None;
    }
    #[cfg(unix)]
    {
        let running = std::env::current_exe()
            .ok()
            .and_then(crate::server::vibed_exe)
            .unwrap_or_else(|| PathBuf::from("vibed"));
        Some(Arc::new(cron::Cron::new(state_dir, default_dir, running)))
    }
    #[cfg(windows)]
    {
        let running = std::env::current_exe()
            .ok()
            .and_then(crate::server::vibed_exe)
            .unwrap_or_else(|| PathBuf::from("vibed.exe"));
        Some(Arc::new(taskschd::TaskScheduler::new(
            state_dir,
            default_dir,
            running,
        )))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = state_dir;
        None
    }
}

/// `<state>/schedules`.
pub const SCHEDULES_DIR: &str = "schedules";
/// `<state>/schedules/runs`.
const RUNS_DIR: &str = "runs";
/// Runs kept per schedule; older ones are deleted.
pub const KEEP_RUNS: usize = 50;
/// Longest prompt or command accepted.
const MAX_JOB_TEXT: usize = 64 * 1024;
/// Longest schedule name.
const MAX_NAME: usize = 200;

/// Whether `id` can name a schedule: 1-64 lowercase ASCII letters, digits
/// and `-` (it goes into file names and onto crontab lines unquoted).
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// A fresh schedule id: 12 hex digits.
pub fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
}

/// Why `s` can't be saved, if it can't (the id is checked separately).
pub fn validate(s: &Schedule) -> Result<(), String> {
    let name = s.name.trim();
    if name.is_empty() {
        return Err("the schedule needs a name".into());
    }
    if name.len() > MAX_NAME {
        return Err(format!("the name is over {MAX_NAME} characters"));
    }
    s.cadence.validate()?;
    let text = match &s.job {
        Job::Shell { command, cwd } => {
            if let Some(cwd) = cwd
                && !cwd.trim().is_empty()
                && !Path::new(cwd.trim()).is_absolute()
            {
                return Err(format!("the folder {cwd} is not an absolute path"));
            }
            command
        }
        Job::ClaudePrompt { prompt, .. } | Job::FileIssues { prompt } => prompt,
        Job::StartSession { prompt, agent } => {
            if agent.as_deref().is_some_and(|a| a.trim().is_empty()) {
                return Err("the agent name is blank".into());
            }
            prompt
        }
    };
    if needs_project(&s.job) && s.project_id.is_none() {
        return Err(format!("{} needs a project", job_words(&s.job)));
    }
    if text.trim().is_empty() {
        return Err(match s.job {
            Job::Shell { .. } => "the job has no command".into(),
            _ => "the job has no prompt".into(),
        });
    }
    if text.len() > MAX_JOB_TEXT {
        return Err(format!("the job is over {} KB", MAX_JOB_TEXT / 1024));
    }
    Ok(())
}

/// Whether `job` only runs in a project (it can't use the home folder).
pub fn needs_project(job: &Job) -> bool {
    matches!(job, Job::StartSession { .. } | Job::FileIssues { .. })
}

/// "starting a session": the job kind in an error message.
fn job_words(job: &Job) -> &'static str {
    match job {
        Job::Shell { .. } => "a shell command",
        Job::ClaudePrompt { .. } => "a Claude prompt",
        Job::StartSession { .. } => "starting a session",
        Job::FileIssues { .. } => "filing issues",
    }
}

/// Schedules and their runs on disk (see the module docs).
#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    /// The store in `dir` (`<state>/schedules`); created on first save.
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn file(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.toml"))
    }

    fn runs_dir(&self, id: &str) -> PathBuf {
        self.dir.join(RUNS_DIR).join(id)
    }

    /// Every readable schedule, by name (then id). Unreadable files are
    /// skipped (and logged).
    pub fn list(&self) -> Vec<Schedule> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut list: Vec<Schedule> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name();
                let id = name.to_str()?.strip_suffix(".toml")?;
                if !valid_id(id) {
                    return None;
                }
                match self.get(id) {
                    Ok(s) => s,
                    Err(err) => {
                        eprintln!("vibed: schedule {id}: {err}");
                        None
                    }
                }
            })
            .collect();
        list.sort_by(|a, b| (a.name.to_lowercase(), &a.id).cmp(&(b.name.to_lowercase(), &b.id)));
        list
    }

    /// The schedule `id`, `None` if there is none.
    pub fn get(&self, id: &str) -> io::Result<Option<Schedule>> {
        if !valid_id(id) {
            return Ok(None);
        }
        let text = match std::fs::read_to_string(self.file(id)) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let mut s: Schedule = toml::from_str(&text)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        // The file name is the id.
        s.id = id.to_string();
        Ok(Some(s))
    }

    /// Write `s` (its id must be valid) as `<id>.toml`, atomically.
    pub fn save(&self, s: &Schedule) -> io::Result<()> {
        if !valid_id(&s.id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{:?} is not a schedule id", s.id),
            ));
        }
        let text = toml::to_string(s)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        write_atomic(&self.dir, &self.file(&s.id), text.as_bytes())
    }

    /// Delete the schedule and its runs. `false` if there was no such
    /// schedule.
    pub fn delete(&self, id: &str) -> io::Result<bool> {
        if !valid_id(id) {
            return Ok(false);
        }
        let existed = match std::fs::remove_file(self.file(id)) {
            Ok(()) => true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => return Err(e),
        };
        match std::fs::remove_dir_all(self.runs_dir(id)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        Ok(existed)
    }

    /// The schedule's kept runs, newest first (unreadable ones skipped).
    pub fn runs(&self, id: &str) -> Vec<ScheduleRun> {
        let mut runs: Vec<ScheduleRun> = self
            .run_files(id)
            .into_iter()
            .rev()
            .filter_map(|(_, path)| {
                let bytes = std::fs::read(&path).ok()?;
                serde_json::from_slice(&bytes).ok()
            })
            .collect();
        runs.sort_by(|a, b| b.id.cmp(&a.id));
        runs
    }

    /// The schedule's newest run, if any.
    pub fn last_run(&self, id: &str) -> Option<ScheduleRun> {
        self.run_files(id).into_iter().rev().find_map(|(_, path)| {
            let bytes = std::fs::read(&path).ok()?;
            serde_json::from_slice(&bytes).ok()
        })
    }

    /// `(run id, path)` of the schedule's run files, oldest first.
    fn run_files(&self, id: &str) -> Vec<(String, PathBuf)> {
        if !valid_id(id) {
            return Vec::new();
        }
        let Ok(entries) = std::fs::read_dir(self.runs_dir(id)) else {
            return Vec::new();
        };
        let mut files: Vec<(String, PathBuf)> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name();
                let run = name.to_str()?.strip_suffix(".json")?.to_string();
                Some((run, e.path()))
            })
            .collect();
        files.sort();
        files
    }

    /// A run id for the schedule that sorts after all its others: the
    /// unix time in milliseconds, zero-padded to 16 digits (bumped past
    /// the newest existing one).
    pub fn new_run_id(&self, id: &str, now_ms: u64) -> String {
        let newest = self
            .run_files(id)
            .last()
            .and_then(|(run, _)| run.parse::<u64>().ok());
        let ms = match newest {
            Some(n) if n >= now_ms => n + 1,
            _ => now_ms,
        };
        format!("{ms:016}")
    }

    /// Write `run` (replacing an earlier write of it), atomically.
    pub fn save_run(&self, run: &ScheduleRun) -> io::Result<()> {
        if !valid_id(&run.schedule_id) || !run.id.bytes().all(|b| b.is_ascii_digit()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "bad schedule or run id",
            ));
        }
        let dir = self.runs_dir(&run.schedule_id);
        let bytes = serde_json::to_vec(run)?;
        write_atomic(&dir, &dir.join(format!("{}.json", run.id)), &bytes)
    }

    /// Delete all but the newest `keep` runs of the schedule.
    pub fn prune_runs(&self, id: &str, keep: usize) {
        let files = self.run_files(id);
        let extra = files.len().saturating_sub(keep);
        for (_, path) in &files[..extra] {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Schedule ids that have a runs folder (for the startup sweep).
    pub fn ids_with_runs(&self) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(self.dir.join(RUNS_DIR)) else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter_map(|e| e.file_name().to_str().map(str::to_string))
            .filter(|id| valid_id(id))
            .collect()
    }
}

/// Longest timeout a schedule may set: a day.
const MAX_TIMEOUT_SECS: u32 = 24 * 60 * 60;
/// [`ScheduleInfo::last_run`]'s output: its last 4 KB.
const LAST_RUN_OUTPUT: usize = 4 * 1024;
/// Output in a [`vibe_proto::ServerMsg::ScheduleRuns`] reply, all runs
/// together; older runs are cut to their end ([`MIN_RUN_OUTPUT`] at least)
/// once it is spent.
const RUNS_REPLY_OUTPUT: usize = 6 * 1024 * 1024;
const MIN_RUN_OUTPUT: usize = 4 * 1024;

/// Unix seconds now.
fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// "45 s", "30 min", "2 h", "1 h 30 min".
pub(crate) fn duration_words(d: Duration) -> String {
    let s = d.as_secs();
    match (s / 3600, (s % 3600) / 60, s % 60) {
        (0, 0, s) => format!("{s} s"),
        (0, m, 0) => format!("{m} min"),
        (h, 0, 0) => format!("{h} h"),
        (0, m, s) => format!("{m} min {s} s"),
        (h, m, _) => format!("{h} h {m} min"),
    }
}

/// The run timeout of `s`.
pub fn timeout_of(s: &Schedule) -> Duration {
    let secs = match s.timeout_secs {
        0 => vibe_proto::schedule::DEFAULT_TIMEOUT_SECS,
        n => n.min(MAX_TIMEOUT_SECS),
    };
    Duration::from_secs(u64::from(secs))
}

/// The daemon's schedules: the store, the runs going now, and the job
/// runner (see the module docs).
pub(crate) struct Schedules {
    store: Store,
    /// Schedule id -> id of its run going now.
    running: Mutex<HashMap<String, String>>,
    updates: broadcast::Sender<Push>,
    sessions: Arc<SessionManager>,
    projects: Arc<ProjectManager>,
    /// Runs are spawned on it (requests are handled on blocking threads).
    rt: tokio::runtime::Handle,
    /// The host's scheduler the schedules are synced into; `None`: they
    /// run only with "Run now".
    backend: Mutex<Option<Arc<dyn SchedulerBackend>>>,
    /// Why the last sync failed, until one works.
    sync_error: Mutex<Option<String>>,
    /// Held across a sync's store read and backend write, so two syncs
    /// can't land an older list last.
    sync_lock: Mutex<()>,
    /// Announces a session a schedule started (see
    /// [`Schedules::set_publisher`]).
    publisher: std::sync::OnceLock<Publisher>,
    /// Hears every finished run (see [`Schedules::set_notifier`]).
    notifier: std::sync::OnceLock<RunNotifier>,
}

/// Takes a schedule's entry out of [`Schedules::running`] when its run
/// task ends, however it ends.
struct RunningGuard {
    schedules: Arc<Schedules>,
    id: String,
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.schedules.running().remove(&self.id);
    }
}

impl Schedules {
    /// The schedules in `dir` (`<state>/schedules`). Must be called inside
    /// the daemon's runtime. A run left `Running` by a daemon that stopped
    /// mid-run is marked `Failed`.
    pub fn new(
        dir: PathBuf,
        sessions: Arc<SessionManager>,
        projects: Arc<ProjectManager>,
        updates: broadcast::Sender<Push>,
    ) -> Arc<Self> {
        let store = Store::new(dir);
        for id in store.ids_with_runs() {
            for mut run in store.runs(&id) {
                if run.status == ScheduleRunStatus::Running {
                    run.status = ScheduleRunStatus::Failed;
                    run.finished = Some(now_secs());
                    if !run.output.is_empty() && !run.output.ends_with('\n') {
                        run.output.push('\n');
                    }
                    run.output
                        .push_str("[vibe: vibed stopped before the run ended]");
                    let _ = store.save_run(&run);
                }
            }
        }
        Arc::new(Self {
            store,
            running: Mutex::new(HashMap::new()),
            updates,
            sessions,
            projects,
            rt: tokio::runtime::Handle::current(),
            backend: Mutex::new(None),
            sync_error: Mutex::new(None),
            sync_lock: Mutex::new(()),
            publisher: std::sync::OnceLock::new(),
            notifier: std::sync::OnceLock::new(),
        })
    }

    /// Sync the schedules into `backend` from now on, starting with one
    /// sync now in the background (which also repairs the block after a
    /// hand edit).
    pub fn set_backend(self: &Arc<Self>, backend: Option<Arc<dyn SchedulerBackend>>) {
        *self.backend.lock().unwrap_or_else(|e| e.into_inner()) = backend;
        *self.sync_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let this = Arc::clone(self);
        self.rt.spawn_blocking(move || this.sync());
    }

    fn backend(&self) -> Option<Arc<dyn SchedulerBackend>> {
        self.backend
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Bring the host's scheduler in line with the store. A failure is
    /// logged and kept for [`Self::status`]; the schedules stay saved.
    pub fn sync(&self) {
        let _one = self.sync_lock.lock().unwrap_or_else(|e| e.into_inner());
        let Some(backend) = self.backend() else {
            return;
        };
        let result = backend.sync(&self.store.list());
        if let Err(e) = &result {
            eprintln!("vibed: schedules: syncing {}: {e}", backend.name());
        }
        *self.sync_error.lock().unwrap_or_else(|e| e.into_inner()) = result.err();
    }

    /// Whether the schedules will fire on their own, and if not why.
    pub fn status(&self) -> SchedulerStatus {
        let Some(backend) = self.backend() else {
            return SchedulerStatus {
                backend: String::new(),
                problem: Some(
                    "this daemon has no OS scheduler, so schedules run only with Run now".into(),
                ),
            };
        };
        let mut status = backend.status();
        if status.problem.is_none()
            && let Some(e) = self
                .sync_error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        {
            status.problem = Some(format!("updating the {} jobs failed: {e}", backend.name()));
        }
        status
    }

    /// `ClientMsg::ListForeignSchedules`: the scheduler's status and the
    /// host's jobs Vibe doesn't manage.
    pub fn foreign(&self) -> (SchedulerStatus, Vec<ForeignSchedule>) {
        let entries = self
            .backend()
            .map(|b| b.foreign_entries())
            .unwrap_or_default();
        (self.status(), entries)
    }

    fn running(&self) -> MutexGuard<'_, HashMap<String, String>> {
        self.running.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Every schedule with its newest run, for `ServerMsg::Schedules`.
    pub fn infos(&self) -> Vec<ScheduleInfo> {
        let running = self.running().clone();
        self.store
            .list()
            .into_iter()
            .map(|schedule| {
                let last_run = self.store.last_run(&schedule.id).map(|mut r| {
                    cut_output(&mut r, LAST_RUN_OUTPUT);
                    r
                });
                ScheduleInfo {
                    describe: schedule.cadence.describe(),
                    running: running.contains_key(&schedule.id),
                    last_run,
                    schedule,
                }
            })
            .collect()
    }

    /// Tell every client the schedules changed; returns the list.
    fn changed(&self) -> Vec<ScheduleInfo> {
        let list = self.infos();
        let _ = self.updates.send(Push::Schedules(list.clone()));
        list
    }

    /// `ClientMsg::UpsertSchedule`.
    pub fn upsert(&self, mut s: Schedule) -> Result<Vec<ScheduleInfo>, EditError> {
        let invalid = |m: String| (ErrorCode::InvalidRequest, m);
        s.name = s.name.trim().to_string();
        if let Job::Shell { cwd, .. } = &mut s.job
            && cwd.as_deref().is_some_and(|c| c.trim().is_empty())
        {
            *cwd = None;
        }
        if let Job::StartSession { agent, .. } = &mut s.job {
            *agent = agent
                .as_deref()
                .map(str::trim)
                .filter(|a| !a.is_empty())
                .map(str::to_string);
            if let Some(a) = agent.as_deref()
                && !self.sessions.agents().contains_key(a)
            {
                return Err(invalid(format!("there is no agent named {a:?}")));
            }
        }
        validate(&s).map_err(invalid)?;
        if s.id.is_empty() {
            s.id = new_id();
            s.created_at = now_secs();
        } else if !valid_id(&s.id) {
            return Err(invalid(format!("{:?} is not a schedule id", s.id)));
        } else {
            let old = self.store.get(&s.id).map_err(io_fail)?;
            match old {
                Some(old) => s.created_at = old.created_at,
                None if s.created_at == 0 => s.created_at = now_secs(),
                None => {}
            }
        }
        if let Some(p) = &s.project_id {
            self.projects
                .path_of(p)
                .map_err(|e| (crate::server::error_code(&e), e.to_string()))?;
        }
        s.timeout_secs = s.timeout_secs.min(MAX_TIMEOUT_SECS);
        self.store.save(&s).map_err(io_fail)?;
        self.sync();
        Ok(self.changed())
    }

    /// `ClientMsg::DeleteSchedule`. A run going on finishes, unrecorded.
    pub fn delete(&self, id: &str) -> Result<Vec<ScheduleInfo>, EditError> {
        if !self.store.delete(id).map_err(io_fail)? {
            return Err(not_found(id));
        }
        self.sync();
        Ok(self.changed())
    }

    /// `ClientMsg::ListScheduleRuns`: newest first, with the output of
    /// older runs cut once the reply holds [`RUNS_REPLY_OUTPUT`].
    pub fn runs(&self, id: &str) -> Result<Vec<ScheduleRun>, EditError> {
        let mut runs = self.store.runs(id);
        if runs.is_empty() && self.store.get(id).map_err(io_fail)?.is_none() {
            return Err(not_found(id));
        }
        let mut budget = RUNS_REPLY_OUTPUT;
        for r in &mut runs {
            cut_output(r, budget.max(MIN_RUN_OUTPUT));
            budget = budget.saturating_sub(r.output.len());
        }
        Ok(runs)
    }

    /// `ClientMsg::RunScheduleNow`: start the schedule's job (or record a
    /// `Skipped` run when one is still going) and return that run. The job
    /// goes on in the background; `ScheduleRunStarted` and
    /// `ScheduleRunFinished` are pushed to every client.
    pub fn fire(
        self: &Arc<Self>,
        id: &str,
        trigger: ScheduleTrigger,
    ) -> Result<ScheduleRun, EditError> {
        let schedule = self
            .store
            .get(id)
            .map_err(io_fail)?
            .ok_or_else(|| not_found(id))?;
        if trigger == ScheduleTrigger::Timer && !schedule.enabled {
            return Err((
                ErrorCode::Conflict,
                format!("schedule {:?} is turned off", schedule.name),
            ));
        }
        let now = now_secs();
        let mut running = self.running();
        let mut run = ScheduleRun {
            id: self.store.new_run_id(id, now_ms()),
            schedule_id: id.to_string(),
            trigger,
            started: now,
            finished: None,
            status: ScheduleRunStatus::Running,
            output: String::new(),
            exit_code: None,
            session_id: None,
            issues: Vec::new(),
            format: OutputFormat::Text,
        };
        if let Some(going) = running.get(id) {
            run.status = ScheduleRunStatus::Skipped;
            run.finished = Some(now);
            run.output = format!("[vibe: skipped, run {going} is still going]");
            drop(running);
            self.record(&run);
            let _ = self
                .updates
                .send(Push::ScheduleRunFinished(Box::new(run.clone())));
            return Ok(run);
        }
        running.insert(id.to_string(), run.id.clone());
        drop(running);
        let guard = RunningGuard {
            schedules: Arc::clone(self),
            id: id.to_string(),
        };
        self.record(&run);
        let _ = self
            .updates
            .send(Push::ScheduleRunStarted(Box::new(run.clone())));

        let prepared = self.prepare(&schedule);
        let page = matches!(schedule.job, Job::ClaudePrompt { html: true, .. });
        let timeout = timeout_of(&schedule);
        let this = Arc::clone(self);
        let started = run.clone();
        self.rt.spawn(async move {
            let mut run = started;
            let mut outcome = match prepared {
                Ok(Prepared::Process(spec)) => schedule_jobs::execute(spec, timeout).await,
                Ok(Prepared::Issues { spec, out, dir }) => {
                    let mut outcome = schedule_jobs::execute(*spec, timeout).await;
                    // Filed is filed, however the run ended.
                    run.issues = crate::schedule_issues_mcp::read_filed(&out);
                    drop(dir);
                    add_note(&mut outcome.output, &issues_note(&run.issues));
                    outcome
                }
                Ok(Prepared::Session { project_id, opts }) => {
                    let st = Arc::clone(&this);
                    let started =
                        tokio::task::spawn_blocking(move || st.start_session(&project_id, *opts))
                            .await
                            .unwrap_or_else(|e| Err(format!("starting the session failed: {e}")));
                    match started {
                        Ok((session_id, outcome)) => {
                            run.session_id = Some(session_id);
                            outcome
                        }
                        Err(why) => Outcome::failed(why),
                    }
                }
                Err(why) => Outcome::failed(why),
            };
            if page {
                run.format = page_output(&mut outcome);
            }
            run.status = outcome.status;
            run.output = outcome.output;
            run.exit_code = outcome.exit_code;
            run.finished = Some(now_secs());
            let st = Arc::clone(&this);
            let rec = run.clone();
            let _ = tokio::task::spawn_blocking(move || {
                st.record(&rec);
                st.notify_finished(&rec);
            })
            .await;
            // Not running any more before anyone hears it ended, so a fire
            // right after `ScheduleRunFinished` isn't skipped.
            drop(guard);
            let _ = this.updates.send(Push::ScheduleRunFinished(Box::new(run)));
        });
        Ok(run)
    }

    /// Save `run` and prune the schedule's old runs, unless the schedule
    /// was deleted meanwhile.
    fn record(&self, run: &ScheduleRun) {
        if !matches!(self.store.get(&run.schedule_id), Ok(Some(_))) {
            return;
        }
        if let Err(e) = self.store.save_run(run) {
            eprintln!(
                "vibed: saving run {} of schedule {}: {e}",
                run.id, run.schedule_id
            );
        }
        self.store.prune_runs(&run.schedule_id, KEEP_RUNS);
    }

    /// The folder a schedule runs in: its project's checkout, else home.
    fn workdir(&self, s: &Schedule) -> Result<PathBuf, String> {
        match &s.project_id {
            Some(p) => self
                .projects
                .path_of(p)
                .map_err(|e| format!("the schedule's project: {e}")),
            None => {
                crate::platform::home_dir().ok_or_else(|| "no home folder to run in".to_string())
            }
        }
    }

    /// Tell every client about session `id` (through the daemon's
    /// `State::publish` once [`Self::set_publisher`] ran).
    fn publish_session(&self, id: &str) {
        if let Some(publish) = self.publisher.get() {
            publish(id);
        } else if let Ok(info) = self.sessions.get(id) {
            let _ = self.updates.send(Push::Session(info));
        }
    }

    /// Announce sessions a schedule starts with `publish` (the daemon's
    /// `State::publish`, so the session list sees them at once).
    pub fn set_publisher(&self, publish: Publisher) {
        let _ = self.publisher.set(publish);
    }

    /// Tell the notification hub about finished runs with `notify` (the
    /// daemon's `Hub::schedule_ran`).
    pub fn set_notifier(&self, notify: RunNotifier) {
        let _ = self.notifier.set(notify);
    }

    /// Hand finished `run` to the notifier, with its schedule as it is now
    /// (an edit of "Notify me" mid-run counts); a run of a schedule
    /// deleted meanwhile, which isn't recorded either, isn't told.
    fn notify_finished(&self, run: &ScheduleRun) {
        let Some(notify) = self.notifier.get() else {
            return;
        };
        if let Ok(Some(s)) = self.store.get(&run.schedule_id) {
            notify(&s, run);
        }
    }

    /// Run a [`Job::StartSession`] (blocking): the new session's id and
    /// the run's outcome, or why it couldn't start.
    fn start_session(
        &self,
        project_id: &str,
        opts: vibe_core::CreateOpts,
    ) -> Result<(String, Outcome), String> {
        let info = self
            .sessions
            .create(project_id, opts)
            .map_err(|e| format!("couldn't start the session: {e}"))?;
        self.publish_session(&info.id);
        let outcome = Outcome {
            status: ScheduleRunStatus::Succeeded,
            output: format!(
                "Started a {} session on branch {}.",
                info.agent, info.branch
            ),
            exit_code: None,
            cut: false,
        };
        Ok((info.id, outcome))
    }

    /// The `vibed` the issue job's tool server runs as: the hooks' (the
    /// real binary, also when the daemon is hosted by a test), else this
    /// process.
    fn vibed_exe(&self) -> PathBuf {
        self.sessions
            .hooks()
            .and_then(|h| h.command.first().cloned())
            .map(PathBuf::from)
            .or_else(|| std::env::current_exe().ok())
            .unwrap_or_else(|| PathBuf::from("vibed"))
    }

    /// What to run for `s`, or why it can't run.
    fn prepare(&self, s: &Schedule) -> Result<Prepared, String> {
        if let Job::FileIssues { prompt } = &s.job {
            if s.project_id.is_none() {
                return Err("filing issues needs a project".into());
            }
            let checkout = self.workdir(s)?;
            let program = self
                .sessions
                .claude_command()
                .map_err(|e| format!("the claude CLI was not found: {e}"))?;
            let dir = tempfile::Builder::new()
                .prefix("vibe-schedule-issues-")
                .tempdir()
                .map_err(|e| format!("couldn't make a temp folder: {e}"))?;
            let out = dir.path().join("filed.jsonl");
            let opts = self.sessions.claude_options();
            let spec = Spec {
                program,
                args: issue_job_args(
                    opts.skip_permissions,
                    opts.model.as_deref(),
                    &self.vibed_exe(),
                    &checkout,
                    &out,
                ),
                raw_args: false,
                cwd: checkout,
                path: self.sessions.agent_path().map(|p| p.to_os_string()),
                stdin: Some(prompt.clone()),
                merge_stderr: false,
            };
            return Ok(Prepared::Issues {
                spec: Box::new(spec),
                out,
                dir,
            });
        }
        if let Job::StartSession { prompt, agent } = &s.job {
            let project_id = s
                .project_id
                .clone()
                .ok_or("starting a session needs a project")?;
            let opts = Box::new(vibe_core::CreateOpts {
                agent: agent.clone(),
                prompt: Some(prompt.clone()),
                title: Some(s.name.clone()),
                ..vibe_core::CreateOpts::default()
            });
            return Ok(Prepared::Session { project_id, opts });
        }
        self.prepare_process(s).map(Prepared::Process)
    }

    /// The process to run for a shell or Claude prompt job.
    fn prepare_process(&self, s: &Schedule) -> Result<Spec, String> {
        let path = self.sessions.agent_path().map(|p| p.to_os_string());
        match &s.job {
            Job::Shell { command, cwd } => {
                let cwd = match cwd {
                    Some(c) => PathBuf::from(c),
                    None => self.workdir(s)?,
                };
                if !cwd.is_dir() {
                    return Err(format!("the folder {} doesn't exist", cwd.display()));
                }
                let (program, args, raw_args) = shell_argv(command);
                Ok(Spec {
                    program,
                    args,
                    raw_args,
                    cwd,
                    path,
                    stdin: None,
                    merge_stderr: true,
                })
            }
            Job::ClaudePrompt { prompt, html } => {
                let program = self
                    .sessions
                    .claude_command()
                    .map_err(|e| format!("the claude CLI was not found: {e}"))?;
                let opts = self.sessions.claude_options();
                Ok(Spec {
                    program,
                    args: claude_args(opts.skip_permissions, opts.model.as_deref(), *html),
                    raw_args: false,
                    cwd: self.workdir(s)?,
                    path,
                    stdin: Some(prompt.clone()),
                    merge_stderr: false,
                })
            }
            Job::StartSession { .. } | Job::FileIssues { .. } => Err("not a process job".into()),
        }
    }
}

/// Announces a session to every client (see [`Schedules::set_publisher`]).
pub type Publisher = Box<dyn Fn(&str) + Send + Sync>;

/// Hears a schedule's finished run (see [`Schedules::set_notifier`]).
pub type RunNotifier = Box<dyn Fn(&Schedule, &ScheduleRun) + Send + Sync>;

/// How a run's job is carried out.
enum Prepared {
    /// A process (shell, `claude -p`).
    Process(Spec),
    /// A `claude -p` with the issue tool server, which records what it
    /// filed in `out` (in `dir`, deleted after the run).
    Issues {
        spec: Box<Spec>,
        out: PathBuf,
        dir: tempfile::TempDir,
    },
    /// A Vibe session, as `ClientMsg::CreateSession` starts one.
    Session {
        project_id: String,
        opts: Box<vibe_core::CreateOpts>,
    },
}

/// `claude -p` for a prompt job: the answer as plain text on stdout, the
/// prompt on stdin, not saved as a resumable session. The user's settings,
/// hooks and MCP servers stay on. Without `skip_permissions` only the web
/// tools are let through (nobody is there to answer a prompt). With `html`
/// the page kit's instructions go in the system prompt, so the answer is a
/// kit fragment ([`page_output`] keeps it).
pub(crate) fn claude_args(skip_permissions: bool, model: Option<&str>, html: bool) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-p".into(),
        "--output-format".into(),
        "text".into(),
        "--no-session-persistence".into(),
    ];
    if let Some(m) = model.filter(|m| !m.trim().is_empty()) {
        args.push("--model".into());
        args.push(m.trim().into());
    }
    if skip_permissions {
        args.push("--dangerously-skip-permissions".into());
    } else {
        // `--flag=value`: the list flags are variadic.
        args.push("--allowedTools=WebSearch,WebFetch".into());
    }
    if html {
        args.push("--append-system-prompt".into());
        args.push(vibe_page::prompt_instructions());
    }
    args
}

/// What a page job's (a Claude prompt with `html` on) finished run keeps:
/// a succeeded answer holding a kit fragment becomes just the fragment, as
/// [`OutputFormat::Html`]; anything else stays text. An answer over the
/// output cap lost its start, so its markup is broken: it stays text, with
/// a note saying why.
pub(crate) fn page_output(outcome: &mut Outcome) -> OutputFormat {
    if outcome.status != ScheduleRunStatus::Succeeded {
        return OutputFormat::Text;
    }
    if outcome.cut {
        add_note(
            &mut outcome.output,
            &format!(
                "[vibe: the answer was over {} KB, so only its end is kept, as text]",
                schedule_jobs::MAX_OUTPUT / 1024
            ),
        );
        return OutputFormat::Text;
    }
    let Some(fragment) = vibe_page::extract_fragment(&outcome.output) else {
        return OutputFormat::Text;
    };
    outcome.output = fragment;
    OutputFormat::Html
}

/// `run`'s output cut to about `cap` bytes for a reply: a text keeps its
/// end ([`schedule_jobs::tail_text`]); a page, which a cut would break,
/// becomes its text preview instead.
fn cut_output(run: &mut ScheduleRun, cap: usize) {
    if run.output.len() <= cap {
        return;
    }
    match run.format {
        OutputFormat::Text => run.output = schedule_jobs::tail_text(&run.output, cap),
        OutputFormat::Html => {
            // A char is at most 4 bytes.
            run.output = vibe_page::text_preview(&run.output, cap / 4);
            run.format = OutputFormat::Text;
        }
    }
}

/// `claude -p` for a "file issues" job: [`claude_args`] plus the issue
/// tool server ([`crate::schedule_issues_mcp`]) for `checkout`, recording
/// into `out`, and a system prompt saying how to use it. The user's
/// settings and MCP servers stay on. Without `skip_permissions` only the
/// read-only and web tools and the filer are let through; `gh` is never,
/// so every issue goes through the filer and onto the run.
pub(crate) fn issue_job_args(
    skip_permissions: bool,
    model: Option<&str>,
    vibed: &Path,
    checkout: &Path,
    out: &Path,
) -> Vec<String> {
    use crate::schedule_issues_mcp::{DEFAULT_MAX, SERVER};
    let config = serde_json::json!({
        "mcpServers": {
            SERVER: {
                "type": "stdio",
                "command": vibed.to_string_lossy(),
                "args": [
                    "schedule-issues-mcp",
                    "--dir", checkout.to_string_lossy(),
                    "--out", out.to_string_lossy(),
                    "--max", DEFAULT_MAX.to_string(),
                ],
            }
        }
    });
    let mut args: Vec<String> = claude_args(skip_permissions, model, false)
        .into_iter()
        .filter(|a| !a.starts_with("--allowedTools="))
        .collect();
    if !skip_permissions {
        args.push(format!(
            "--allowedTools=Read,Grep,Glob,WebSearch,WebFetch,mcp__{SERVER}"
        ));
    }
    args.push("--disallowedTools=Bash(gh:*)".into());
    args.push(format!("--mcp-config={config}"));
    args.push("--append-system-prompt".into());
    args.push(ISSUE_JOB_PROMPT.replace("{max}", &DEFAULT_MAX.to_string()));
    args
}

/// The system prompt of a "file issues" job.
const ISSUE_JOB_PROMPT: &str = "# Scheduled issue filing\n\n\
This is a scheduled run in the project's checkout, and nobody is watching. Do the task you are given, and file each GitHub issue it calls for with the `file_issue` tool (a short specific title, a Markdown body, optional labels). Each call files a real issue at once, so file every issue once, and only what the task asks for. Filing nothing is a fine result when there is nothing to file. Never create issues any other way (no `gh`). At most {max} issues per run. End with a short summary: the issues you filed, with their numbers, or why there was nothing to file.";

/// The line a "file issues" run ends its output with.
fn issues_note(issues: &[vibe_proto::FiledIssue]) -> String {
    match issues {
        [] => "[vibe: nothing filed]".into(),
        [one] => format!("[vibe: filed #{} {}]", one.number, one.title),
        many => format!(
            "[vibe: filed {} issues: {}]",
            many.len(),
            many.iter()
                .map(|i| format!("#{}", i.number))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// `note` on a line of its own at the end of `output`.
fn add_note(output: &mut String, note: &str) {
    if !output.is_empty() && !output.ends_with('\n') {
        output.push('\n');
    }
    output.push_str(note);
}

/// The user's shell running `command`: `$SHELL -c` (`/bin/sh` without a
/// usable `$SHELL`), or `cmd.exe /C` on Windows (verbatim arguments).
fn shell_argv(command: &str) -> (PathBuf, Vec<String>, bool) {
    if cfg!(windows) {
        let cmd = std::env::var_os("ComSpec")
            .filter(|c| !c.is_empty())
            .map_or_else(|| PathBuf::from("cmd.exe"), PathBuf::from);
        return (cmd, vec!["/C".into(), command.into()], true);
    }
    let shell = std::env::var_os("SHELL")
        .map(PathBuf::from)
        .filter(|s| s.is_absolute() && s.is_file())
        .unwrap_or_else(|| PathBuf::from("/bin/sh"));
    (shell, vec!["-c".into(), command.into()], false)
}

fn io_fail(e: io::Error) -> EditError {
    (ErrorCode::Io, format!("schedules: {e}"))
}

fn not_found(id: &str) -> EditError {
    (ErrorCode::NotFound, format!("schedule {id} not found"))
}

/// Write `bytes` to a temp file in `dir` (created if needed) and rename it
/// over `target`.
fn write_atomic(dir: &Path, target: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write as _;
    std::fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.persist(target).map_err(|e| e.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibe_proto::{Cadence, ScheduleRunStatus, ScheduleTrigger, TimeOfDay, Weekday};

    fn schedule(id: &str, name: &str) -> Schedule {
        Schedule {
            id: id.into(),
            name: name.into(),
            enabled: true,
            cadence: Cadence::Weekly {
                days: vec![Weekday::Mon, Weekday::Fri],
                at: TimeOfDay::new(7, 30),
            },
            job: Job::Shell {
                command: "echo hi".into(),
                cwd: None,
            },
            project_id: None,
            created_at: 1_767_000_000,
            timeout_secs: 0,
            notify: true,
        }
    }

    fn run(schedule_id: &str, id: &str) -> ScheduleRun {
        ScheduleRun {
            id: id.into(),
            schedule_id: schedule_id.into(),
            trigger: ScheduleTrigger::Manual,
            started: 1,
            finished: Some(2),
            status: ScheduleRunStatus::Succeeded,
            output: format!("run {id}\n"),
            exit_code: Some(0),
            session_id: None,
            issues: Vec::new(),
            format: OutputFormat::Text,
        }
    }

    #[test]
    fn ids_are_safe_on_a_crontab_line() {
        assert!(valid_id("a1b2-c3"));
        assert!(valid_id(&new_id()));
        assert_eq!(new_id().len(), 12);
        for bad in ["", "A1", "a b", "a;rm", "../x", "a/b", &"a".repeat(65)] {
            assert!(!valid_id(bad), "{bad:?}");
        }
    }

    #[test]
    fn notify_me_defaults_on_and_round_trips() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = Store::new(tmp.path().join("schedules"));
        let mut s = schedule("quiet", "Every 5 min");
        s.notify = false;
        store.save(&s).unwrap();
        assert!(!store.get("quiet").unwrap().unwrap().notify);
        // A schedule saved before "Notify me" existed notifies.
        let old = toml::to_string(&schedule("old", "Old"))
            .unwrap()
            .lines()
            .filter(|l| !l.starts_with("notify"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!old.contains("notify"));
        std::fs::write(tmp.path().join("schedules/old.toml"), old).unwrap();
        assert!(store.get("old").unwrap().unwrap().notify);
    }

    #[test]
    fn every_cadence_and_job_round_trips_through_toml() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = Store::new(tmp.path().join("schedules"));
        let cadences = [
            Cadence::EveryMinutes(5),
            Cadence::EveryHours(2),
            Cadence::Daily {
                at: TimeOfDay::new(0, 0),
            },
            Cadence::Weekly {
                days: vec![Weekday::Sat],
                at: TimeOfDay::new(23, 59),
            },
            Cadence::Monthly {
                day: 31,
                at: TimeOfDay::new(12, 0),
            },
        ];
        let jobs = [
            Job::Shell {
                command: "make \"backup\"\nexit 0".into(),
                cwd: Some("/srv".into()),
            },
            Job::Shell {
                command: "ls".into(),
                cwd: None,
            },
            Job::ClaudePrompt {
                prompt: "Summarize today's news.\nKeep it short.".into(),
                html: false,
            },
            Job::ClaudePrompt {
                prompt: "News".into(),
                html: true,
            },
            Job::StartSession {
                prompt: "Triage".into(),
                agent: Some("claude".into()),
            },
            Job::StartSession {
                prompt: "Triage".into(),
                agent: None,
            },
            Job::FileIssues {
                prompt: "One issue per TODO".into(),
            },
        ];
        for (i, cadence) in cadences.iter().enumerate() {
            for (j, job) in jobs.iter().enumerate() {
                let s = Schedule {
                    id: format!("s{i}-{j}"),
                    cadence: cadence.clone(),
                    job: job.clone(),
                    project_id: (j == 0).then(|| "proj".into()),
                    timeout_secs: 60,
                    notify: true,
                    ..schedule("x", "Name")
                };
                store.save(&s).unwrap();
                assert_eq!(store.get(&s.id).unwrap(), Some(s));
            }
        }
        assert_eq!(store.list().len(), cadences.len() * jobs.len());
    }

    #[test]
    fn list_sorts_by_name_and_skips_broken_files() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("schedules");
        let store = Store::new(dir.clone());
        assert!(store.list().is_empty());
        store.save(&schedule("bbb", "zebra")).unwrap();
        store.save(&schedule("aaa", "Apple")).unwrap();
        std::fs::write(dir.join("broken.toml"), "not = [toml").unwrap();
        std::fs::write(dir.join("BAD.toml"), "").unwrap();
        let names: Vec<String> = store.list().into_iter().map(|s| s.name).collect();
        assert_eq!(names, ["Apple", "zebra"]);
        assert!(store.get("broken").is_err());
        assert_eq!(store.get("nope").unwrap(), None);
        assert_eq!(store.get("../x").unwrap(), None);
    }

    #[test]
    fn delete_removes_the_schedule_and_its_runs() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = Store::new(tmp.path().join("schedules"));
        store.save(&schedule("aaa", "A")).unwrap();
        store.save_run(&run("aaa", "0000000000000001")).unwrap();
        assert_eq!(store.ids_with_runs(), ["aaa"]);
        assert!(store.delete("aaa").unwrap());
        assert!(!store.delete("aaa").unwrap());
        assert!(store.runs("aaa").is_empty());
        assert!(store.ids_with_runs().is_empty());
    }

    #[test]
    fn runs_come_newest_first_and_prune_keeps_the_newest() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = Store::new(tmp.path().join("schedules"));
        let mut ids = Vec::new();
        for i in 0..7u64 {
            // Same millisecond every time: the ids still go up.
            let id = store.new_run_id("aaa", 1_000);
            assert_eq!(id, format!("{:016}", 1_000 + i));
            store.save_run(&run("aaa", &id)).unwrap();
            ids.push(id);
        }
        let got: Vec<String> = store.runs("aaa").into_iter().map(|r| r.id).collect();
        let mut want = ids.clone();
        want.reverse();
        assert_eq!(got, want);
        assert_eq!(store.last_run("aaa").unwrap().id, ids[6]);

        store.prune_runs("aaa", 3);
        let got: Vec<String> = store.runs("aaa").into_iter().map(|r| r.id).collect();
        assert_eq!(got, [ids[6].clone(), ids[5].clone(), ids[4].clone()]);
        // A later clock wins over the bump.
        assert_eq!(store.new_run_id("aaa", 5_000), format!("{:016}", 5_000));
        assert!(store.save_run(&run("aaa", "../../x")).is_err());
    }

    #[test]
    fn claude_jobs_keep_settings_and_only_open_the_web_tools() {
        let args = claude_args(false, None, false);
        assert_eq!(
            args,
            [
                "-p",
                "--output-format",
                "text",
                "--no-session-persistence",
                "--allowedTools=WebSearch,WebFetch"
            ]
        );
        let args = claude_args(true, Some(" opus "), false);
        assert!(args.ends_with(&[
            "--model".into(),
            "opus".into(),
            "--dangerously-skip-permissions".into()
        ]));
        // The user's settings and MCP servers stay on.
        for a in &args {
            assert!(!a.contains("strict-mcp") && !a.contains("setting-sources"));
        }
    }

    #[test]
    fn page_jobs_add_the_kit_instructions() {
        assert!(!claude_args(false, None, false).contains(&"--append-system-prompt".into()));
        let args = claude_args(false, None, true);
        let at = args
            .iter()
            .position(|a| a == "--append-system-prompt")
            .unwrap();
        assert_eq!(args[at + 1], vibe_page::prompt_instructions());
        assert_eq!(args[at + 1..].len(), 1, "{args:?}");
        // The issue job's own system prompt is the only one it gets.
        let issue = issue_job_args(
            false,
            None,
            Path::new("/v"),
            Path::new("/p"),
            Path::new("/o"),
        );
        assert_eq!(
            issue
                .iter()
                .filter(|a| *a == "--append-system-prompt")
                .count(),
            1
        );
    }

    fn outcome(status: ScheduleRunStatus, output: &str, cut: bool) -> Outcome {
        Outcome {
            status,
            output: output.into(),
            exit_code: Some(0),
            cut,
        }
    }

    #[test]
    fn page_answers_keep_just_the_fragment() {
        let mut o = outcome(
            ScheduleRunStatus::Succeeded,
            "Here you go:\n```html\n<h2>News</h2>\n<p>Quiet.</p>\n```\nEnjoy!",
            false,
        );
        assert_eq!(page_output(&mut o), OutputFormat::Html);
        assert_eq!(o.output, "<h2>News</h2>\n<p>Quiet.</p>");

        let mut plain = outcome(ScheduleRunStatus::Succeeded, "Just text.\n", false);
        assert_eq!(page_output(&mut plain), OutputFormat::Text);
        assert_eq!(plain.output, "Just text.\n");

        // A failure keeps all it printed.
        let mut failed = outcome(ScheduleRunStatus::Failed, "<p>half</p>\nboom", false);
        assert_eq!(page_output(&mut failed), OutputFormat::Text);
        assert_eq!(failed.output, "<p>half</p>\nboom");

        // Cut to its end: never a page, and the note says why.
        let mut cut = outcome(
            ScheduleRunStatus::Succeeded,
            "[... 3 KB of earlier output cut ...]\n<p>end</p></section>",
            true,
        );
        assert_eq!(page_output(&mut cut), OutputFormat::Text);
        assert!(cut.output.starts_with("[... 3 KB"), "{}", cut.output);
        assert!(
            cut.output.ends_with("so only its end is kept, as text]"),
            "{}",
            cut.output
        );
    }

    #[test]
    fn replies_turn_long_pages_into_their_text() {
        let mut r = run("a", "1");
        r.format = OutputFormat::Html;
        r.output = "<p>short</p>".into();
        cut_output(&mut r, 1024);
        assert_eq!(
            (r.format, r.output.as_str()),
            (OutputFormat::Html, "<p>short</p>")
        );

        r.output = format!("<h2>Title</h2>{}", "<p>word word</p>".repeat(500));
        cut_output(&mut r, 1024);
        assert_eq!(r.format, OutputFormat::Text);
        assert!(r.output.starts_with("Title"), "{}", r.output);
        assert!(
            r.output.len() <= 1024 && !r.output.contains('<'),
            "{}",
            r.output
        );

        let mut t = run("a", "2");
        t.output = "x".repeat(2000);
        cut_output(&mut t, 1024);
        assert!(t.output.starts_with("[... 1 KB"), "{}", t.output);
    }

    #[test]
    fn issue_jobs_get_the_filer_and_never_gh() {
        let args = issue_job_args(
            false,
            Some("sonnet"),
            Path::new("/opt/vibed"),
            Path::new("/p/widgets"),
            Path::new("/tmp/x/filed.jsonl"),
        );
        assert_eq!(
            args[..6],
            [
                "-p",
                "--output-format",
                "text",
                "--no-session-persistence",
                "--model",
                "sonnet"
            ]
        );
        assert!(args.contains(
            &"--allowedTools=Read,Grep,Glob,WebSearch,WebFetch,mcp__vibe-schedule".into()
        ));
        assert_eq!(
            args.iter()
                .filter(|a| a.starts_with("--allowedTools"))
                .count(),
            1
        );
        assert!(args.contains(&"--disallowedTools=Bash(gh:*)".into()));
        let cfg = args
            .iter()
            .find_map(|a| a.strip_prefix("--mcp-config="))
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(cfg).unwrap();
        let server = &v["mcpServers"]["vibe-schedule"];
        assert_eq!(server["command"], "/opt/vibed");
        assert_eq!(
            server["args"],
            serde_json::json!([
                "schedule-issues-mcp",
                "--dir",
                "/p/widgets",
                "--out",
                "/tmp/x/filed.jsonl",
                "--max",
                "10"
            ])
        );
        let prompt = args.last().unwrap();
        assert!(prompt.contains("file_issue") && prompt.contains("At most 10"));
        // The user's own MCP servers stay on.
        assert!(!args.iter().any(|a| a.contains("strict-mcp")));

        let args = issue_job_args(true, None, Path::new("v"), Path::new("c"), Path::new("o"));
        assert!(args.contains(&"--dangerously-skip-permissions".into()));
        assert!(!args.iter().any(|a| a.starts_with("--allowedTools")));
        assert!(args.contains(&"--disallowedTools=Bash(gh:*)".into()));
    }

    #[test]
    fn the_issues_note_says_what_was_filed() {
        let issue = |n: u64| vibe_proto::FiledIssue {
            number: n,
            title: format!("Issue {n}"),
            url: String::new(),
        };
        assert_eq!(issues_note(&[]), "[vibe: nothing filed]");
        assert_eq!(issues_note(&[issue(7)]), "[vibe: filed #7 Issue 7]");
        assert_eq!(
            issues_note(&[issue(7), issue(8)]),
            "[vibe: filed 2 issues: #7, #8]"
        );
        let mut out = "done".to_string();
        add_note(&mut out, "[n]");
        assert_eq!(out, "done\n[n]");
        let mut out = String::new();
        add_note(&mut out, "[n]");
        assert_eq!(out, "[n]");
    }

    #[test]
    fn timeouts_default_to_30_minutes_and_read_well() {
        let mut s = schedule("a", "x");
        assert_eq!(timeout_of(&s), Duration::from_secs(1800));
        s.timeout_secs = 90;
        assert_eq!(timeout_of(&s), Duration::from_secs(90));
        s.timeout_secs = u32::MAX;
        assert_eq!(timeout_of(&s), Duration::from_secs(86_400));
        let words = |s| duration_words(Duration::from_secs(s));
        assert_eq!(words(45), "45 s");
        assert_eq!(words(1800), "30 min");
        assert_eq!(words(90), "1 min 30 s");
        assert_eq!(words(7200), "2 h");
        assert_eq!(words(5400), "1 h 30 min");
    }

    #[test]
    fn validate_checks_name_cadence_and_job() {
        assert_eq!(validate(&schedule("a", "Backup")), Ok(()));
        assert!(validate(&schedule("a", "  ")).is_err());
        let mut s = schedule("a", "x");
        s.cadence = Cadence::EveryMinutes(0);
        assert!(validate(&s).is_err());
        s = schedule("a", "x");
        s.job = Job::Shell {
            command: " ".into(),
            cwd: None,
        };
        assert!(validate(&s).unwrap_err().contains("command"));
        s.job = Job::Shell {
            command: "ls".into(),
            cwd: Some("relative/dir".into()),
        };
        assert!(validate(&s).unwrap_err().contains("absolute"));
        s.job = Job::ClaudePrompt {
            prompt: "".into(),
            html: true,
        };
        assert!(validate(&s).unwrap_err().contains("prompt"));
        s.job = Job::StartSession {
            prompt: "Triage".into(),
            agent: None,
        };
        assert!(validate(&s).unwrap_err().contains("needs a project"));
        s.project_id = Some("p".into());
        assert_eq!(validate(&s), Ok(()));
        s.job = Job::StartSession {
            prompt: " ".into(),
            agent: None,
        };
        assert!(validate(&s).unwrap_err().contains("prompt"));
        s.job = Job::FileIssues {
            prompt: "File one per TODO".into(),
        };
        assert_eq!(validate(&s), Ok(()));
        s.project_id = None;
        assert!(
            validate(&s)
                .unwrap_err()
                .contains("filing issues needs a project")
        );
    }
}
