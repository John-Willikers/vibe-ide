//! The Run button: each session builds and runs its worktree in a Docker
//! container (see `vibe_run`).
//!
//! A run is a PTY ("run terminal", id `run-…`, attached like a session)
//! running `vibed run-launch` on the launch `vibe_run::docker::launch`
//! plans (plain `docker` calls, no host shell, so Windows works too; see
//! `crate::run_launch`), so clients
//! watch the image build, the compile and the program's output live, and
//! can type into it (Ctrl-C). One run per session: starting another
//! replaces it.
//!
//! - **Server targets** publish their ports on the server's 127.0.0.1 (free
//!   ports picked here); [`Runs::probe`] marks each one ready once it
//!   accepts connections, so the GUI knows when **Open** works.
//! - **Client targets** only build. When the build exits 0, their
//!   artifacts are copied (snapshotted: the project's target dir is shared
//!   and another session may rebuild it) into the state dir, hashed, and
//!   served in chunks ([`Runs::chunk`]) for the client to download and run.
//!
//! Containers and networks carry an owner label (a hash of the state
//! dir), so a daemon only ever removes its own. They are removed when a run
//! is replaced or stopped, when its session ends, and at shutdown; leftovers
//! of a crashed daemon are reaped before its next first run. Nothing here
//! calls Docker until a client asks for a run, so tests and daemons that
//! never run anything never touch it.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use sha2::{Digest as _, Sha256};
use tokio::sync::broadcast;
use vibe_config::config::RunConfig;
use vibe_core::agent_env;
use vibe_core::tools::{ToolSpec, ToolTerminals};
use vibe_proto::{
    ErrorCode, RunArtifact, RunInfo, RunPhase, RunPlace, RunPort, RunProfileInfo, RunTargetInfo,
    SessionStatus, ToolTerminal, UPDATE_CHUNK,
};
use vibe_run::docker::{self, CACHE_SUBDIRS, OWNER_LABEL, Sandbox};
use vibe_run::{CACHE_DIR, RunOn, RunPlan, WORK_DIR};

use crate::server::Push;

/// `VIBED_RUN=off` turns runs off whatever `[run]` says.
pub const OFF_ENV: &str = "VIBED_RUN";
/// How long one port probe waits.
const PROBE_TIMEOUT: Duration = Duration::from_millis(200);
/// How long a `docker rm`/`ps` may take.
const DOCKER_TIMEOUT: Duration = Duration::from_secs(30);
/// How long `docker info` may take before a run (Docker Desktop answers
/// slowly while it starts).
const DOCKER_INFO_TIMEOUT: Duration = Duration::from_secs(20);
/// Largest artifact snapshotted for the client.
const MAX_ARTIFACT: u64 = 4 << 30;
/// Finished run terminals kept (for their logs), daemon-wide.
const KEEP_FINISHED_RUNS: usize = 64;

pub type Fail = (ErrorCode, String);

fn fail(code: ErrorCode, message: impl Into<String>) -> Fail {
    (code, message.into())
}

/// What the run manager needs from the daemon's config.
#[derive(Debug, Clone)]
pub struct RunOptions {
    /// `Some(reason)`: runs are off.
    pub disabled: Option<String>,
    pub docker: Option<String>,
    pub cpus: Option<String>,
    pub memory: Option<String>,
    /// `<state_dir>/run-cache`.
    pub root: PathBuf,
    /// Value of the owner label.
    pub owner: String,
}

impl RunOptions {
    pub fn from_config(c: &RunConfig, state_dir: &Path) -> Self {
        let off = std::env::var(OFF_ENV).is_ok_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "off" | "0" | "false" | "no"
            )
        });
        let disabled = if off {
            Some(format!("Runs are turned off on this server ({OFF_ENV})."))
        } else if !c.enabled {
            Some("Runs are turned off on this server ([run] enabled = false).".into())
        } else {
            None
        };
        let digest = Sha256::digest(state_dir.to_string_lossy().as_bytes());
        Self {
            disabled,
            docker: c.docker.clone(),
            cpus: c.cpus.clone(),
            memory: c.memory.clone(),
            root: state_dir.join("run-cache"),
            owner: digest.iter().take(6).map(|b| format!("{b:02x}")).collect(),
        }
    }
}

/// The daemon's runs, one per session.
pub struct Runs {
    opts: RunOptions,
    path: OsString,
    terms: Arc<ToolTerminals>,
    push: broadcast::Sender<Push>,
    table: Mutex<BTreeMap<String, Entry>>,
    /// Leftovers of an earlier daemon were removed (done before the first
    /// run, so a daemon that never runs anything never calls Docker).
    reaped: AtomicBool,
    /// Sessions with a `start` in progress (one at a time per session).
    starting: Mutex<BTreeSet<String>>,
    /// The `vibed` executable run terminals run as `<it> run-launch`.
    launcher: Mutex<Option<PathBuf>>,
}

/// Removes the session from [`Runs::starting`] when the start is over.
struct Starting<'a>(&'a Runs, String);

impl Drop for Starting<'_> {
    fn drop(&mut self) {
        lock(&self.0.starting).remove(&self.1);
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

struct Entry {
    info: RunInfo,
    plan: RunPlan,
    container: String,
    worktree: PathBuf,
    cache: PathBuf,
    /// Snapshotted artifacts, in `info.artifacts` order.
    artifact_files: Vec<PathBuf>,
    /// A user stopped it (so its exit is `Stopped`, not `Failed`).
    stopping: bool,
}

impl Runs {
    pub fn new(
        opts: RunOptions,
        agent_path: Option<OsString>,
        terms: Arc<ToolTerminals>,
        push: broadcast::Sender<Push>,
    ) -> Arc<Self> {
        let own = std::env::var_os("PATH");
        let path = agent_env::merge_paths(
            agent_path.as_deref(),
            agent_path.is_none().then_some(own.as_deref()).flatten(),
            &agent_env::common_bin_dirs(),
        );
        let runs = Arc::new(Self {
            opts,
            path,
            terms,
            push,
            table: Mutex::new(BTreeMap::new()),
            reaped: AtomicBool::new(false),
            starting: Mutex::new(BTreeSet::new()),
            launcher: Mutex::new(None),
        });
        let weak = Arc::downgrade(&runs);
        runs.terms.set_keep_finished(KEEP_FINISHED_RUNS);
        runs.terms.set_on_exit(move |t| {
            if let Some(r) = Weak::upgrade(&weak) {
                r.on_terminal(t);
            }
        });
        runs
    }

    /// The `vibed` executable that carries out launches (`None`: runs
    /// can't start; e.g. a test binary hosting the daemon).
    pub fn set_launcher(&self, vibed: Option<PathBuf>) {
        *lock(&self.launcher) = vibed;
    }

    fn table(&self) -> MutexGuard<'_, BTreeMap<String, Entry>> {
        lock(&self.table)
    }

    /// At daemon start, when runs were used before: remove what a previous
    /// daemon left (containers, networks, artifact snapshots). Blocking.
    pub fn startup(&self) {
        if !self.opts.root.exists() || self.opts.disabled.is_some() {
            return;
        }
        let _ = std::fs::remove_dir_all(self.opts.root.join("artifacts"));
        if let Ok(docker) = self.docker()
            && !self.reaped.swap(true, Ordering::SeqCst)
        {
            self.reap(&docker);
        }
    }

    /// The `docker` program, or why runs can't work.
    fn docker(&self) -> Result<PathBuf, String> {
        if let Some(why) = &self.opts.disabled {
            return Err(why.clone());
        }
        match &self.opts.docker {
            Some(d) if d.contains('/') => Ok(PathBuf::from(d)),
            Some(d) => agent_env::find_in_path(d, &self.path)
                .ok_or_else(|| format!("{d:?} ([run] docker) is not on the server's PATH.")),
            None => agent_env::find_in_path("docker", &self.path).ok_or_else(|| {
                "Docker isn't installed on the server (no `docker` on its PATH).".to_string()
            }),
        }
    }

    /// The session's targets (blocking: reads the worktree).
    pub fn profile(&self, session_id: &str, worktree: &Path) -> RunProfileInfo {
        let mut out = RunProfileInfo {
            session_id: session_id.to_string(),
            targets: Vec::new(),
            detected: false,
            error: None,
            disabled: self.docker().err(),
        };
        let targets = match vibe_run::load(worktree) {
            Ok(Some(p)) => p.targets,
            Ok(None) => {
                out.detected = true;
                vibe_run::detect::detect(worktree)
            }
            Err(e) => {
                out.error = Some(e.to_string());
                return out;
            }
        };
        out.targets = targets
            .iter()
            .map(|t| {
                let planned = vibe_run::plan(t);
                RunTargetInfo {
                    name: t.name.clone(),
                    module: t.module_name().to_string(),
                    run_on: place(t.run_on),
                    summary: match &planned {
                        Ok(p) => summary(p),
                        Err(_) => t.module_name().to_string(),
                    },
                    error: planned.err().map(|e| e.message),
                }
            })
            .collect();
        out
    }

    /// Start `target` for the session, replacing its current run
    /// (blocking: stops the old container, writes files, spawns the PTY).
    pub fn start(
        &self,
        session_id: &str,
        project_id: &str,
        worktree: &Path,
        target: &str,
    ) -> Result<RunInfo, Fail> {
        let docker = self.docker().map_err(|m| fail(ErrorCode::Conflict, m))?;
        let launcher = lock(&self.launcher).clone().ok_or_else(|| {
            fail(
                ErrorCode::Internal,
                "runs need the vibed executable, which this daemon doesn't know",
            )
        })?;
        let targets = match vibe_run::load(worktree) {
            Ok(Some(p)) => p.targets,
            Ok(None) => vibe_run::detect::detect(worktree),
            Err(e) => return Err(fail(ErrorCode::InvalidRequest, e.to_string())),
        };
        let t = targets.iter().find(|t| t.name == target).ok_or_else(|| {
            fail(
                ErrorCode::NotFound,
                format!("no run target named {target:?}"),
            )
        })?;
        let plan = vibe_run::plan(t).map_err(|e| fail(ErrorCode::InvalidRequest, e.to_string()))?;
        if plan.image.starts_with('-') {
            return Err(fail(
                ErrorCode::InvalidRequest,
                "the image name can't start with '-'",
            ));
        }
        if let Some(df) = &plan.dockerfile {
            // Lexically inside the repo is not enough: no symlinks out.
            let inside = std::fs::canonicalize(worktree.join(df))
                .ok()
                .zip(std::fs::canonicalize(worktree).ok())
                .is_some_and(|(f, root)| f.starts_with(root) && f.is_file());
            if !inside {
                return Err(fail(
                    ErrorCode::InvalidRequest,
                    format!("dockerfile {df:?} is not a file inside the repo"),
                ));
            }
        }
        if !lock(&self.starting).insert(session_id.to_string()) {
            return Err(fail(
                ErrorCode::Conflict,
                "this session's run is already starting",
            ));
        }
        let _starting = Starting(self, session_id.to_string());

        docker_ready(&docker).map_err(|m| fail(ErrorCode::Conflict, m))?;
        if !self.reaped.swap(true, Ordering::SeqCst) {
            self.reap(&docker);
        }
        self.remove(session_id, &docker);

        let io = |e: std::io::Error| fail(ErrorCode::Io, e.to_string());
        let cache = self.opts.root.join("projects").join(cache_name(project_id));
        for d in CACHE_SUBDIRS {
            std::fs::create_dir_all(cache.join(d)).map_err(io)?;
        }
        let images = self.opts.root.join("images");
        if let Some((tag, dockerfile)) = docker::derived_image(&plan) {
            let dir = images.join(tag.rsplit(':').next().unwrap_or_default());
            std::fs::create_dir_all(&dir).map_err(io)?;
            // Named by its content's hash: write it once, atomically, so a
            // concurrent build never reads half of it.
            let file = dir.join("Dockerfile");
            if !file.exists() {
                let tmp = dir.join(format!("Dockerfile.{}", std::process::id()));
                std::fs::write(&tmp, dockerfile).map_err(io)?;
                std::fs::rename(&tmp, &file).map_err(io)?;
            }
        }
        let ports = plan
            .ports
            .iter()
            .map(|p| free_port().map(|h| (h, p.port)))
            .collect::<std::io::Result<Vec<_>>>()
            .map_err(io)?;
        let name = container_name(session_id);
        // The worktree's `.git` link stays read-only: the container must not
        // point it at a repo config that runs commands on the host.
        let git = worktree.join(".git");
        let readonly: Vec<(&Path, &str)> = if git.exists() {
            vec![(git.as_path(), "/work/.git")]
        } else {
            Vec::new()
        };
        let sandbox = Sandbox {
            docker: &docker,
            container: &name,
            network: &name,
            owner: &self.opts.owner,
            session_id,
            worktree,
            cache: &cache,
            images: &images,
            user: crate::platform::docker_user(),
            cpus: self.opts.cpus.clone(),
            memory: self.opts.memory.clone(),
            ports: &ports,
            readonly: &readonly,
        };
        let launch = docker::launch(&plan, &sandbox)
            .ok_or_else(|| fail(ErrorCode::InvalidRequest, "the target has nothing to run"))?;
        // One launch file per session, rewritten by each start.
        let launches = self.opts.root.join("launches");
        std::fs::create_dir_all(&launches).map_err(io)?;
        let launch_file = launches.join(format!("{name}.json"));
        let json =
            serde_json::to_vec(&launch).map_err(|e| fail(ErrorCode::Internal, e.to_string()))?;
        std::fs::write(&launch_file, json).map_err(io)?;
        let title = format!("Run {target}");
        let args = run_launch_args(&launch_file);
        let term = self
            .terms
            .start(ToolSpec {
                title: &title,
                program: &launcher,
                args: &args,
                cwd: worktree,
                path_env: Some(&self.path),
                env: &[],
                find_link: false,
            })
            .map_err(|e| fail(ErrorCode::Io, e.to_string()))?;
        let info = RunInfo {
            id: term.id,
            session_id: session_id.to_string(),
            target: target.to_string(),
            run_on: place(plan.run_on),
            phase: RunPhase::Running,
            ports: plan
                .ports
                .iter()
                .zip(&ports)
                .map(|(p, (host, _))| RunPort {
                    container: p.port,
                    host: *host,
                    path: p.path.clone(),
                    label: p.label.clone(),
                    ready: false,
                })
                .collect(),
            artifacts: Vec::new(),
            args: plan.args.clone(),
            started_at: now(),
            note: None,
        };
        self.table().insert(
            session_id.to_string(),
            Entry {
                info: info.clone(),
                plan,
                container: name,
                worktree: worktree.to_path_buf(),
                cache,
                artifact_files: Vec::new(),
                stopping: false,
            },
        );
        // One lock at a time: guards in format arguments live to the end of
        // the statement.
        let (module, image) = {
            let t = self.table();
            let e = &t[session_id];
            (
                e.plan.module.clone(),
                docker::image_in(&e.plan, &e.container),
            )
        };
        eprintln!(
            "vibed: run {} started: session {session_id}, target {target} ({module} on {:?}), image {image}, ports {:?}",
            info.id,
            info.run_on,
            info.ports
                .iter()
                .map(|p| (p.container, p.host))
                .collect::<Vec<_>>(),
        );
        self.publish(&info);
        Ok(info)
    }

    /// Stop the session's run (blocking). `NotFound` when it has none.
    pub fn stop(&self, session_id: &str) -> Result<RunInfo, Fail> {
        eprintln!("vibed: stopping the run of session {session_id}");
        let (id, container, live) = {
            let mut t = self.table();
            let e = t
                .get_mut(session_id)
                .ok_or_else(|| fail(ErrorCode::NotFound, "this session has no run"))?;
            let live = e.info.phase == RunPhase::Running;
            if live {
                e.stopping = true;
            }
            (e.info.id.clone(), e.container.clone(), live)
        };
        if live {
            // The script first, so it can't start the container after the
            // `rm`.
            let _ = self.terms.stop(&id);
            if let Ok(docker) = self.docker() {
                docker_quiet(&docker, &["rm", "-f", &container]);
            }
            let info = {
                let mut t = self.table();
                let Some(e) = t.get_mut(session_id) else {
                    return Err(fail(ErrorCode::NotFound, "this session has no run"));
                };
                if e.info.phase == RunPhase::Running {
                    e.info.phase = RunPhase::Stopped;
                }
                e.info.clone()
            };
            self.publish(&info);
            return Ok(info);
        }
        self.table()
            .get(session_id)
            .map(|e| e.info.clone())
            .ok_or_else(|| fail(ErrorCode::NotFound, "this session has no run"))
    }

    /// The session ended: stop its run and remove its network (blocking).
    pub fn end_session(&self, session_id: &str) {
        let Ok(docker) = self.docker() else { return };
        let df_tag = self.table().get(session_id).map(|e| {
            e.plan
                .dockerfile
                .as_ref()
                .map(|_| docker::dockerfile_tag(&e.container, &e.plan.target))
        });
        if let Some(df_tag) = df_tag {
            self.remove(session_id, &docker);
            self.table().remove(session_id);
            docker_quiet(&docker, &["network", "rm", &container_name(session_id)]);
            if let Some(tag) = df_tag {
                docker_quiet(&docker, &["image", "rm", &tag]);
            }
        }
    }

    /// This daemon's Run containers' `docker ps` and `docker stats
    /// --no-stream` output (`{{json .}}` lines), for the system pill; `None`
    /// when no run is running (Docker isn't called then) or Docker is
    /// missing or fails. Blocking: `docker stats` takes a second or two.
    pub fn container_stats(&self) -> Option<(String, String)> {
        let active = self
            .table()
            .values()
            .any(|e| e.info.phase == RunPhase::Running);
        if !active {
            return None;
        }
        let docker = self.docker().ok()?;
        let filter = format!("label={OWNER_LABEL}={}", self.opts.owner);
        let ps = docker_output(
            &docker,
            &["ps", "--filter", &filter, "--format", "{{json .}}"],
        )?;
        let ids: Vec<String> = ps
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter_map(|v| Some(v.get("ID")?.as_str()?.to_string()))
            .collect();
        if ids.is_empty() {
            return Some((ps, String::new()));
        }
        let mut args = vec!["stats", "--no-stream", "--format", "{{json .}}"];
        args.extend(ids.iter().map(String::as_str));
        let stats = docker_output(&docker, &args)?;
        Some((ps, stats))
    }

    /// Every session's run.
    pub fn list(&self) -> Vec<RunInfo> {
        self.table().values().map(|e| e.info.clone()).collect()
    }

    /// Up to [`UPDATE_CHUNK`] bytes of artifact `index` of run `run_id`
    /// from `offset`, and its size (blocking).
    pub fn chunk(&self, run_id: &str, index: u32, offset: u64) -> Result<(Vec<u8>, u64), Fail> {
        if offset == 0 {
            eprintln!("vibed: run {run_id}: client downloading artifact {index}");
        }
        let path = self
            .table()
            .values()
            .find(|e| e.info.id == run_id)
            .and_then(|e| e.artifact_files.get(index as usize).cloned())
            .ok_or_else(|| fail(ErrorCode::NotFound, "that artifact is gone; run again"))?;
        let io = |e: std::io::Error| fail(ErrorCode::Io, e.to_string());
        let mut file = std::fs::File::open(&path).map_err(io)?;
        let total = file.metadata().map_err(io)?.len();
        if offset > total {
            return Err(fail(
                ErrorCode::InvalidRequest,
                format!("offset {offset} is past the end ({total} bytes)"),
            ));
        }
        file.seek(SeekFrom::Start(offset)).map_err(io)?;
        let mut bytes = vec![0u8; (total - offset).min(UPDATE_CHUNK as u64) as usize];
        file.read_exact(&mut bytes).map_err(io)?;
        Ok((bytes, total))
    }

    /// Check unready ports of live server runs (blocking, quick); push
    /// the runs whose ports came up. `true` while any port still waits.
    pub fn probe(&self) -> bool {
        let todo: Vec<(String, u16)> = self
            .table()
            .iter()
            .filter(|(_, e)| e.info.phase == RunPhase::Running)
            .flat_map(|(sid, e)| {
                e.info
                    .ports
                    .iter()
                    .filter(|p| !p.ready)
                    .map(move |p| (sid.clone(), p.host))
            })
            .collect();
        if todo.is_empty() {
            return false;
        }
        let mut ready = 0;
        for (sid, host) in &todo {
            if listening(*host) {
                ready += 1;
                let mut t = self.table();
                if let Some(e) = t.get_mut(sid)
                    && e.info.phase == RunPhase::Running
                {
                    if let Some(p) = e.info.ports.iter_mut().find(|p| p.host == *host) {
                        p.ready = true;
                    }
                    // Under the lock: a newer phase is never overtaken.
                    self.publish(&e.info);
                }
            }
        }
        todo.len() > ready
    }

    /// Remove every container and network this daemon made (blocking).
    pub fn shutdown(&self) {
        if !self.reaped.load(Ordering::SeqCst) {
            return; // Never ran anything.
        }
        if let Ok(docker) = self.docker() {
            self.reap(&docker);
        }
    }

    /// The run terminal changed (it exited): settle the run's phase.
    fn on_terminal(&self, t: ToolTerminal) {
        let SessionStatus::Exited { code } = t.status else {
            return;
        };
        // A built client target: copy its artifacts out first, without
        // holding the table (they can be large).
        let pending = {
            let table = self.table();
            let Some(e) = table.values().find(|e| e.info.id == t.id) else {
                return;
            };
            if e.info.phase != RunPhase::Running {
                return;
            }
            (code == Some(0) && !e.stopping && e.plan.run_on == RunOn::Client).then(|| {
                (
                    e.plan.artifacts.clone(),
                    e.worktree.clone(),
                    e.cache.clone(),
                )
            })
        };
        let snap = pending.map(|(artifacts, worktree, cache)| {
            snapshot(&t.id, &artifacts, &worktree, &cache, &self.opts.root)
        });
        let mut table = self.table();
        let Some(e) = table.values_mut().find(|e| e.info.id == t.id) else {
            return;
        };
        if e.info.phase != RunPhase::Running {
            return;
        }
        let ended = if e.stopping {
            RunPhase::Stopped
        } else if code != Some(0) {
            RunPhase::Failed { code }
        } else {
            match snap {
                Some(Ok((files, artifacts))) => {
                    e.artifact_files = files;
                    e.info.artifacts = artifacts;
                    RunPhase::Ready
                }
                Some(Err(why)) => {
                    e.info.note = Some(why);
                    RunPhase::Failed { code: None }
                }
                None => RunPhase::Succeeded,
            }
        };
        eprintln!(
            "vibed: run {} ended: exit {code:?} -> {ended:?}{}{}",
            t.id,
            if e.info.artifacts.is_empty() && e.artifact_files.is_empty() {
                ""
            } else {
                ", artifacts "
            },
            e.info
                .artifacts
                .iter()
                .map(|a| format!("{} ({} bytes)", a.name, a.size))
                .collect::<Vec<_>>()
                .join(", "),
        );
        if let Some(n) = &e.info.note {
            eprintln!("vibed: run {}: {n}", t.id);
        }
        e.info.phase = ended;
        self.publish(&e.info);
    }

    /// Stop and forget the session's container (blocking).
    fn remove(&self, session_id: &str, docker: &Path) {
        let old = self.table().get_mut(session_id).map(|e| {
            e.stopping = true;
            (e.info.id.clone(), e.container.clone())
        });
        if let Some((id, container)) = old {
            let _ = self.terms.stop(&id);
            docker_quiet(docker, &["rm", "-f", &container]);
            let _ = std::fs::remove_dir_all(self.opts.root.join("artifacts").join(&id));
        }
    }

    /// Remove containers and networks with this daemon's owner label.
    fn reap(&self, docker: &Path) {
        let filter = format!("label={OWNER_LABEL}={}", self.opts.owner);
        let lists: [(&[&str], &[&str]); 2] = [
            (&["ps", "-aq", "--filter", &filter], &["rm", "-f"]),
            (
                &["network", "ls", "-q", "--filter", &filter],
                &["network", "rm"],
            ),
        ];
        for (what, rm) in lists {
            let Some(out) = docker_output(docker, what) else {
                continue;
            };
            let ids: Vec<&str> = out.split_whitespace().collect();
            if !ids.is_empty() {
                let mut args: Vec<&str> = rm.to_vec();
                args.extend(ids);
                docker_quiet(docker, &args);
            }
        }
    }

    fn publish(&self, info: &RunInfo) {
        let _ = self.push.send(Push::Run(info.clone()));
    }
}

/// Copy a finished client run's artifacts out of the shared cache into
/// `<root>/artifacts/<run id>/`, hashing them on the way. Only regular
/// files (no symlinks, devices or FIFOs), up to [`MAX_ARTIFACT`] each,
/// with distinct names.
fn snapshot(
    run_id: &str,
    paths: &[String],
    worktree: &Path,
    cache: &Path,
    root: &Path,
) -> Result<(Vec<PathBuf>, Vec<RunArtifact>), String> {
    let dir = root.join("artifacts").join(run_id);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let mut files = Vec::new();
    let mut artifacts: Vec<RunArtifact> = Vec::new();
    for a in paths {
        let src = host_path(a, worktree, cache)
            .ok_or_else(|| format!("artifact {a} is outside the mounts"))?;
        let name = src
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .ok_or_else(|| format!("artifact {a} has no file name"))?;
        if artifacts.iter().any(|x| x.name.eq_ignore_ascii_case(&name)) {
            return Err(format!("two artifacts are named {name}"));
        }
        let meta = std::fs::symlink_metadata(&src)
            .map_err(|err| format!("artifact {a} wasn't built ({}): {err}", src.display()))?;
        if !meta.file_type().is_file() {
            return Err(format!("artifact {a} is not a regular file"));
        }
        if meta.len() > MAX_ARTIFACT {
            return Err(format!("artifact {a} is over {} GiB", MAX_ARTIFACT >> 30));
        }
        let dest = dir.join(&name);
        let input = std::fs::File::open(&src)
            .map_err(|err| format!("artifact {a} wasn't built ({}): {err}", src.display()))?;
        let mut input = input.take(MAX_ARTIFACT);
        let mut output = std::fs::File::create(&dest).map_err(|e| e.to_string())?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 1 << 20];
        let mut size = 0u64;
        loop {
            let n = input.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            output.write_all(&buf[..n]).map_err(|e| e.to_string())?;
            size += n as u64;
        }
        let sha256 = hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        files.push(dest);
        artifacts.push(RunArtifact { name, size, sha256 });
    }
    Ok((files, artifacts))
}

/// A container path (`vibe_run::container_path` form) on the host.
fn host_path(container: &str, worktree: &Path, cache: &Path) -> Option<PathBuf> {
    let rel = |root: &str| {
        container
            .strip_prefix(root)
            .and_then(|r| r.strip_prefix('/'))
            .map(str::to_string)
    };
    if let Some(r) = rel(WORK_DIR) {
        Some(worktree.join(r))
    } else {
        rel(CACHE_DIR).map(|r| cache.join(r))
    }
}

fn place(r: RunOn) -> RunPlace {
    match r {
        RunOn::Server => RunPlace::Server,
        RunOn::Client => RunPlace::Client,
    }
}

fn summary(p: &RunPlan) -> String {
    let what = match p.run_on {
        RunOn::Server => p.run.as_deref().or(p.build.as_deref()),
        RunOn::Client => p.build.as_deref(),
    }
    .and_then(|c| c.lines().last())
    .unwrap_or_default();
    let image = p.dockerfile.as_deref().unwrap_or(&p.image);
    format!("{} · {image} · {what}", p.module)
}

/// Whether something answers on 127.0.0.1:`port`. Docker's proxy accepts
/// connections on a published port before the program listens, then closes
/// them at once: a connection that stays open (or sends data) is the
/// program.
fn listening(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut s) = TcpStream::connect_timeout(&addr, PROBE_TIMEOUT) else {
        return false;
    };
    let _ = s.set_read_timeout(Some(PROBE_TIMEOUT));
    let mut b = [0u8; 1];
    match s.read(&mut b) {
        Ok(0) => false,
        Ok(_) => true,
        Err(e) => matches!(
            e.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ),
    }
}

/// The project's cache dir name: readable, and a hash so distinct ids
/// never share one.
fn cache_name(project_id: &str) -> String {
    let digest = Sha256::digest(project_id.as_bytes());
    let hex: String = digest.iter().take(4).map(|b| format!("{b:02x}")).collect();
    format!("{}-{hex}", sanitize(project_id))
}

/// `vibe-run-<session id>`, safe for Docker names.
fn container_name(session_id: &str) -> String {
    format!("vibe-run-{}", sanitize(session_id))
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .take(48)
        .collect()
}

fn free_port() -> std::io::Result<u16> {
    Ok(TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port())
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Run docker, ignoring its output and outcome (killed after
/// [`DOCKER_TIMEOUT`]).
/// `[run-launch, <file>]`: how a run terminal starts (never a shell).
fn run_launch_args(file: &Path) -> Vec<String> {
    vec![
        crate::run_launch::SUBCOMMAND.to_string(),
        file.to_string_lossy().into_owned(),
    ]
}

/// Ok when the Docker engine answers `docker info`; otherwise a message
/// that says what to do (see [`docker_down_message`]).
fn docker_ready(docker: &Path) -> Result<(), String> {
    let child = Command::new(docker)
        .args(["info", "--format", "{{.ServerVersion}}"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Can't run {}: {e}", docker.display()))?;
    // On a thread, so a hanging Docker can't hold the run up for long.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(DOCKER_INFO_TIMEOUT) {
        Ok(Ok(out)) if out.status.success() => Ok(()),
        Ok(Ok(out)) => Err(docker_down_message(
            &String::from_utf8_lossy(&out.stderr),
            cfg!(any(windows, target_os = "macos")),
        )),
        Ok(Err(e)) => Err(format!("Can't run {}: {e}", docker.display())),
        Err(_) => Err(format!(
            "Docker didn't answer within {} s. If Docker Desktop is still starting, wait and try again.",
            DOCKER_INFO_TIMEOUT.as_secs()
        )),
    }
}

/// What to tell the user when `docker info` failed with `stderr`.
/// `desktop`: Docker Desktop's platforms (Windows, macOS).
fn docker_down_message(stderr: &str, desktop: bool) -> String {
    let lower = stderr.to_ascii_lowercase();
    let down = [
        "cannot connect to the docker daemon",
        "is the docker daemon running",
        "error during connect",
        "docker desktop is not running",
        "dockerdesktoplinuxengine",
        "docker_engine",
    ]
    .iter()
    .any(|s| lower.contains(s));
    let first = stderr
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("docker info failed");
    if down && desktop {
        "Docker isn't running. Start Docker Desktop and try again.".into()
    } else if down {
        "Docker isn't running on the server. Start it (e.g. `sudo systemctl start docker`) and try again.".into()
    } else if lower.contains("permission denied") {
        format!("Docker is installed, but this user can't use it: {first}")
    } else {
        format!("Docker isn't working: {first}")
    }
}

fn docker_quiet(docker: &Path, args: &[&str]) {
    let _ = docker_run(docker, args, false);
}

/// Docker's stdout when it succeeds.
fn docker_output(docker: &Path, args: &[&str]) -> Option<String> {
    docker_run(docker, args, true)
}

fn docker_run(docker: &Path, args: &[&str], capture: bool) -> Option<String> {
    let mut child = Command::new(docker)
        .args(args)
        .stdin(Stdio::null())
        .stdout(if capture {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(out) = stdout.as_mut() {
            let _ = out.read_to_string(&mut s);
        }
        s
    });
    let deadline = std::time::Instant::now() + DOCKER_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let out = reader.join().unwrap_or_default();
    status.filter(|s| s.success()).map(|_| out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docker_down_is_explained() {
        let win = "error during connect: Get \"http://%2F%2F.%2Fpipe%2FdockerDesktopLinuxEngine/v1.47/info\": open //./pipe/dockerDesktopLinuxEngine: The system cannot find the file specified.";
        assert_eq!(
            docker_down_message(win, true),
            "Docker isn't running. Start Docker Desktop and try again."
        );
        let linux = "Cannot connect to the Docker daemon at unix:///var/run/docker.sock. Is the docker daemon running?";
        assert!(
            docker_down_message(linux, false).starts_with("Docker isn't running on the server.")
        );
        assert!(
            docker_down_message("permission denied while trying to connect", false)
                .starts_with("Docker is installed, but this user can't use it")
        );
        assert_eq!(
            docker_down_message("", false),
            "Docker isn't working: docker info failed"
        );
    }

    /// A run terminal starts `vibed run-launch`, never a host shell (there
    /// is no `/bin/sh` on Windows).
    #[test]
    fn run_terminals_start_vibed_not_a_shell() {
        let args = run_launch_args(Path::new("launches/vibe-run-abc.json"));
        assert_eq!(args[0], "run-launch");
        assert!(args.iter().all(|a| !a.contains("/bin/sh") && a != "-c"));
    }

    #[test]
    fn a_proxy_that_hangs_up_is_not_listening() {
        // Like docker-proxy with nothing behind it: accept, then close.
        let l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = l.local_addr().unwrap().port();
        let t = std::thread::spawn(move || drop(l.accept().unwrap()));
        assert!(!listening(port));
        t.join().unwrap();
        // A server that keeps the connection open is.
        let l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = l.local_addr().unwrap().port();
        let t = std::thread::spawn(move || {
            let (c, _) = l.accept().unwrap();
            std::thread::sleep(PROBE_TIMEOUT * 3);
            drop(c);
        });
        assert!(listening(port));
        t.join().unwrap();
        assert!(!listening(free_port().unwrap()), "nothing there");
    }

    #[test]
    fn project_caches_never_collide() {
        assert_ne!(cache_name("my_app"), cache_name("my-app"));
        assert!(cache_name("images").starts_with("images-"));
    }

    #[test]
    fn names_are_docker_safe() {
        assert_eq!(
            container_name("7530E3C8-f800_46c2"),
            "vibe-run-7530e3c8-f800-46c2"
        );
    }

    // Container paths are unix paths; the worktree here is one too.
    #[cfg(unix)]
    #[test]
    fn container_paths_map_to_the_mounts() {
        let (wt, cache) = (Path::new("/w"), Path::new("/c"));
        assert_eq!(
            host_path("/work/dist/a.exe", wt, cache),
            Some("/w/dist/a.exe".into())
        );
        assert_eq!(
            host_path("/cache/target/x", wt, cache),
            Some("/c/target/x".into())
        );
        assert_eq!(host_path("/etc/x", wt, cache), None);
        assert_eq!(host_path("/workx", wt, cache), None);
    }

    #[test]
    fn the_owner_is_stable_per_state_dir() {
        let c = RunConfig::default();
        let a = RunOptions::from_config(&c, Path::new("/home/u/.vibe"));
        let b = RunOptions::from_config(&c, Path::new("/tmp/test-state"));
        assert_eq!(a.owner.len(), 12);
        assert_ne!(a.owner, b.owner);
        assert_eq!(
            a.owner,
            RunOptions::from_config(&c, Path::new("/home/u/.vibe")).owner
        );
    }
}
