//! The Run button: each session builds and runs its worktree in a Docker
//! container (see `vibe_run`).
//!
//! A run is a PTY ("run terminal", id `run-…`, attached like a session)
//! running `vibed run-launch` on the launch `vibe_run::docker::launch`
//! plans (plain `docker` calls, no host shell, so Windows works too; see
//! `crate::run_launch`), so clients
//! watch the image build, the compile and the program's output live, and
//! can type into it (Ctrl-C). One run per scope ([`RunScope`]): starting
//! another replaces it. A session's run builds its worktree; a project's
//! run (keyed `project:<id>`) builds the project's main checkout as it
//! sits on disk, and lives until it is stopped, replaced or the daemon
//! shuts down. A session's run and its project's never replace each other.
//!
//! - **Server targets** publish their ports on the server's 127.0.0.1 (free
//!   ports picked here); [`Runs::probe`] marks each one ready once it
//!   accepts connections, so the GUI knows when **Open** works.
//! - **Client targets** only build. When the build exits 0, their
//!   artifacts are copied (snapshotted: the project's target dir is shared
//!   and another session may rebuild it) into the state dir, hashed, and
//!   served in chunks ([`Runs::chunk`]) for the client to download and run.
//! - **Host targets** (`run_on = "host"`) skip Docker: the run terminal
//!   runs `vibed run-launch --host <file>`, which runs the plan's build and
//!   program straight on this machine, in the run's checkout, through
//!   the host's shell (`vibe_run::host`). The terminal's PTY owns the
//!   process tree (a process group on unix, a Job Object on Windows), so
//!   **Stop** ends the program with everything it started. Only the GUI
//!   knows whether it shares this machine, so it offers these targets on
//!   local connections only.
//!
//! Targets can use the Run modules of the plugins their project enables
//! (`.vibe/plugins.toml`, plugins installed under `<state_dir>/plugins`),
//! and projects without a run profile get those plugins' suggested
//! targets. A worktree without its own `.vibe/plugins.toml` uses the
//! project's main checkout's (Settings → Plugins writes it there), so
//! enabling a plugin applies to open sessions before it is committed.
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
    ErrorCode, LauncherExit, RunArtifact, RunEnd, RunInfo, RunModuleInfo, RunPhase, RunPlace,
    RunPort, RunProfileInfo, RunScope, RunTargetInfo, SessionStatus, ToolTerminal, UPDATE_CHUNK,
};
use vibe_run::docker::{self, CACHE_SUBDIRS, OWNER_LABEL, Sandbox};
use vibe_run::{
    CACHE_DIR, Modules, PLUGIN_DIR, PlanContext, RunOn, RunPlan, Shell, Target, WORK_DIR,
};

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
/// Where installed plugins live, under the state dir.
const PLUGINS_DIR: &str = "plugins";
/// How often a run whose `docker run` client exited checks whether its
/// container is gone.
const CONTAINER_POLL: Duration = Duration::from_secs(1);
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
    /// Installed plugins (`<state_dir>/plugins`): their Run modules.
    pub plugins: PathBuf,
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
            plugins: state_dir.join(PLUGINS_DIR),
        }
    }
}

/// The daemon's runs, one per scope (keyed by [`run_key`]).
pub struct Runs {
    opts: RunOptions,
    path: OsString,
    terms: Arc<ToolTerminals>,
    push: broadcast::Sender<Push>,
    table: Mutex<BTreeMap<String, Entry>>,
    /// Leftovers of an earlier daemon were removed (done before the first
    /// run, so a daemon that never runs anything never calls Docker).
    reaped: AtomicBool,
    /// Run keys with a `start` in progress (one at a time per scope).
    starting: Mutex<BTreeSet<String>>,
    /// The `vibed` executable run terminals run as `<it> run-launch`.
    launcher: Mutex<Option<PathBuf>>,
}

/// Removes the run key from [`Runs::starting`] when the start is over.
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

impl Entry {
    /// Its container's name (host runs have none).
    fn container(&self) -> Option<&str> {
        (self.plan.run_on != RunOn::Host).then_some(self.container.as_str())
    }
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

    /// The Run modules the project at `worktree` can use: the built-in
    /// ones and those of the plugins it enables (blocking: reads the
    /// plugins folder and the worktree's `.vibe/plugins.toml`, else the
    /// one in `main`, the project's main checkout).
    fn modules(&self, worktree: &Path, main: Option<&Path>) -> Result<Modules, String> {
        let set = vibe_plugin::PluginSet::scan(&self.opts.plugins);
        let root = vibe_plugin::plugins_root(worktree, main);
        let modules = Modules::for_worktree(&set, root).map_err(|e| e.to_string())?;
        for note in &modules.shadowed {
            eprintln!("vibed: run modules: {note}");
        }
        Ok(modules)
    }

    /// The worktree's targets: its profile, else the suggested ones (with
    /// `true`).
    fn targets(worktree: &Path, modules: &Modules) -> Result<(Vec<Target>, bool), String> {
        match vibe_run::load(worktree) {
            Ok(Some(p)) => Ok((p.targets, false)),
            Ok(None) => Ok((vibe_run::detect::detect_with(worktree, modules), true)),
            Err(e) => Err(e.to_string()),
        }
    }

    /// The scope's targets (blocking: reads the worktree). `main` is the
    /// project's main checkout, whose `.vibe/plugins.toml` applies when the
    /// worktree has none (`None` when `worktree` is the main checkout).
    pub fn profile(
        &self,
        scope: &RunScope,
        worktree: &Path,
        main: Option<&Path>,
    ) -> RunProfileInfo {
        let mut out = RunProfileInfo {
            scope: scope.clone(),
            branch: None,
            targets: Vec::new(),
            detected: false,
            error: None,
            disabled: self.opts.disabled.clone(),
            plugins_from_main: Vec::new(),
            modules: Vec::new(),
        };
        let root = vibe_plugin::plugins_root(worktree, main);
        if root != worktree {
            out.plugins_from_main = vibe_plugin::enabled_for(root).unwrap_or_default();
        }
        let docker = self.docker();
        let found = self.modules(worktree, main).and_then(|m| {
            out.modules = module_infos(&m);
            Self::targets(worktree, &m).map(|t| (m, t))
        });
        let (modules, (targets, detected)) = match found {
            Ok(f) => f,
            Err(e) => {
                out.disabled = out.disabled.or(docker.err());
                out.error = Some(e);
                return out;
            }
        };
        out.detected = detected;
        let cx = PlanContext::new(worktree);
        out.targets = targets
            .iter()
            .map(|t| {
                let planned = modules.plan(t, &cx);
                RunTargetInfo {
                    name: t.name.clone(),
                    module: t.module_name().to_string(),
                    run_on: place(modules.run_on(t)),
                    summary: match &planned {
                        Ok(p) => summary(p),
                        Err(_) => t.module_name().to_string(),
                    },
                    error: planned.err().map(|e| e.message),
                }
            })
            .collect();
        // Without Docker, only host targets can run: the whole view is
        // off unless there are some.
        if out.disabled.is_none()
            && let Err(why) = docker
        {
            let host = |t: &RunTargetInfo| t.run_on == RunPlace::Host && t.error.is_none();
            if out.targets.iter().any(host) {
                for t in out
                    .targets
                    .iter_mut()
                    .filter(|t| t.run_on != RunPlace::Host)
                {
                    t.error.get_or_insert_with(|| why.clone());
                }
            } else {
                out.disabled = Some(why);
            }
        }
        out
    }

    /// `SaveRunProfile`: write the suggested targets as the worktree's
    /// `.vibe/run.toml` and return the fresh profile (blocking). Never
    /// replaces an existing file (`Conflict`).
    pub fn save_profile(
        &self,
        scope: &RunScope,
        worktree: &Path,
        main: Option<&Path>,
    ) -> Result<RunProfileInfo, Fail> {
        let exists = || {
            fail(
                ErrorCode::Conflict,
                format!("{} already exists", vibe_run::PROFILE_PATH),
            )
        };
        if worktree.join(vibe_run::PROFILE_PATH).exists() {
            return Err(exists());
        }
        let modules = self
            .modules(worktree, main)
            .map_err(|m| fail(ErrorCode::Conflict, m))?;
        let targets = vibe_run::detect::detect_with(worktree, &modules);
        if targets.is_empty() {
            return Err(fail(
                ErrorCode::Conflict,
                "nothing to save: no targets are suggested for this repo",
            ));
        }
        vibe_run::profile::create(worktree, &targets).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                exists()
            } else {
                fail(
                    ErrorCode::Io,
                    format!("{}: {e}", worktree.join(vibe_run::PROFILE_PATH).display()),
                )
            }
        })?;
        Ok(self.profile(scope, worktree, main))
    }

    /// Start `target` for the scope, replacing its current run
    /// (blocking: stops the old container, writes files, spawns the PTY).
    /// `project_id` is the scope's project (its build cache).
    pub fn start(
        &self,
        scope: &RunScope,
        project_id: &str,
        worktree: &Path,
        main: Option<&Path>,
        target: &str,
    ) -> Result<RunInfo, Fail> {
        if let Some(why) = &self.opts.disabled {
            return Err(fail(ErrorCode::Conflict, why.clone()));
        }
        let launcher = lock(&self.launcher).clone().ok_or_else(|| {
            fail(
                ErrorCode::Internal,
                "runs need the vibed executable, which this daemon doesn't know",
            )
        })?;
        let modules = self
            .modules(worktree, main)
            .map_err(|m| fail(ErrorCode::InvalidRequest, m))?;
        let (targets, _) =
            Self::targets(worktree, &modules).map_err(|m| fail(ErrorCode::InvalidRequest, m))?;
        let t = targets.iter().find(|t| t.name == target).ok_or_else(|| {
            fail(
                ErrorCode::NotFound,
                format!("no run target named {target:?}"),
            )
        })?;
        let plan = modules
            .plan(t, &PlanContext::new(worktree))
            .map_err(|e| fail(ErrorCode::InvalidRequest, e.to_string()))?;
        let key = run_key(scope);
        if plan.run_on == RunOn::Host {
            return self.start_host(scope, &key, worktree, plan, &launcher);
        }
        let docker = self.docker().map_err(|m| fail(ErrorCode::Conflict, m))?;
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
        if !lock(&self.starting).insert(key.clone()) {
            return Err(already_starting(scope));
        }
        let _starting = Starting(self, key.clone());

        docker_ready(&docker).map_err(|m| fail(ErrorCode::Conflict, m))?;
        if !self.reaped.swap(true, Ordering::SeqCst) {
            self.reap(&docker);
        }
        self.remove(&key);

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
        let name = container_name(&key);
        let work_id = work_id(&key);
        // The worktree's `.git` link stays read-only: the container must not
        // point it at a repo config that runs commands on the host.
        let git = worktree.join(".git");
        let mut readonly: Vec<(&Path, &str)> = if git.exists() {
            vec![(git.as_path(), "/work/.git")]
        } else {
            Vec::new()
        };
        // A plugin module's folder (`{plugin_dir}`), read-only.
        if let Some(dir) = &plan.plugin_dir {
            readonly.push((dir.as_path(), PLUGIN_DIR));
        }
        let sandbox = Sandbox {
            docker: &docker,
            container: &name,
            network: &name,
            owner: &self.opts.owner,
            session_id: &work_id,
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
        // One launch file per scope, rewritten by each start.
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
                hold_while_tree: true,
            })
            .map_err(|e| fail(ErrorCode::Io, e.to_string()))?;
        let info = RunInfo {
            id: term.id,
            scope: scope.clone(),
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
            launcher_exit: None,
            ended: None,
        };
        self.table().insert(
            key.clone(),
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
            let e = &t[&key];
            (
                e.plan.module.clone(),
                docker::image_in(&e.plan, &e.container),
            )
        };
        eprintln!(
            "vibed: run {} started: {key}, target {target} ({module} on {:?}), image {image}, ports {:?}",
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

    /// Start host plan `plan` (see the module docs): no Docker at all. The
    /// run terminal runs `vibed run-launch --host <file>` in the worktree,
    /// with the plan's `env`.
    fn start_host(
        &self,
        scope: &RunScope,
        key: &str,
        worktree: &Path,
        plan: RunPlan,
        launcher: &Path,
    ) -> Result<RunInfo, Fail> {
        let launch = vibe_run::host::host_launch(&plan, Shell::host())
            .ok_or_else(|| fail(ErrorCode::InvalidRequest, "the target has nothing to run"))?;
        if !lock(&self.starting).insert(key.to_string()) {
            return Err(already_starting(scope));
        }
        let _starting = Starting(self, key.to_string());
        self.remove(key);

        let io = |e: std::io::Error| fail(ErrorCode::Io, e.to_string());
        let launches = self.opts.root.join("launches");
        std::fs::create_dir_all(&launches).map_err(io)?;
        let launch_file = launches.join(format!("{}-host.json", container_name(key)));
        let json =
            serde_json::to_vec(&launch).map_err(|e| fail(ErrorCode::Internal, e.to_string()))?;
        std::fs::write(&launch_file, json).map_err(io)?;
        // Like a client run's program: it can tell its output is captured.
        let env: Vec<(String, String)> =
            std::iter::once((vibe_launch::RUN_ENV.to_string(), "1".to_string()))
                .chain(plan.env.iter().map(|(k, v)| (k.clone(), v.clone())))
                .collect();
        let title = format!("Run {}", plan.target);
        let args = run_launch_host_args(&launch_file);
        let term = self
            .terms
            .start(ToolSpec {
                title: &title,
                program: launcher,
                args: &args,
                cwd: worktree,
                path_env: Some(&self.path),
                env: &env,
                find_link: false,
                hold_while_tree: true,
            })
            .map_err(|e| fail(ErrorCode::Io, e.to_string()))?;
        let info = RunInfo {
            id: term.id,
            scope: scope.clone(),
            target: plan.target.clone(),
            run_on: RunPlace::Host,
            phase: RunPhase::Running,
            ports: Vec::new(),
            artifacts: Vec::new(),
            args: Vec::new(),
            started_at: now(),
            note: None,
            launcher_exit: None,
            ended: None,
        };
        eprintln!(
            "vibed: run {} started: {key}, target {} ({} on the host), in {}",
            info.id,
            plan.target,
            plan.module,
            worktree.display(),
        );
        self.table().insert(
            key.to_string(),
            Entry {
                info: info.clone(),
                plan,
                container: String::new(),
                worktree: worktree.to_path_buf(),
                cache: PathBuf::new(),
                artifact_files: Vec::new(),
                stopping: false,
            },
        );
        self.publish(&info);
        Ok(info)
    }

    /// Stop the scope's run (blocking). `NotFound` when it has none.
    ///
    /// A run is live, and gets stopped, while anything of it runs: its
    /// phase is `Running`, or its terminal's process tree or its container
    /// is still up. Returns once all of it is gone; an error naming what
    /// survived if not. The run then stays `Running`, marked as stopping:
    /// if the survivors exit later, it settles `Stopped`.
    pub fn stop(&self, scope: &RunScope) -> Result<RunInfo, Fail> {
        let key = run_key(scope);
        eprintln!("vibed: stopping the run of {key}");
        let none = || fail(ErrorCode::NotFound, no_run(scope));
        let (id, container, running) = {
            let t = self.table();
            let e = t.get(&key).ok_or_else(none)?;
            (
                e.info.id.clone(),
                e.container().map(str::to_string),
                e.info.phase == RunPhase::Running,
            )
        };
        let live = running
            || self.terms.tree_alive(&id).unwrap_or(false)
            || container
                .as_deref()
                .is_some_and(|c| self.container_up(c) == Some(true));
        if live {
            if let Some(e) = self.table().get_mut(&key) {
                e.stopping = true;
            }
            // The script first, so it can't start the container after the
            // `rm`. A host run is its terminal's process tree: stopping the
            // terminal kills all of it.
            let killed = self.kill_tree(&id);
            if let Some(container) = container
                && let Ok(docker) = self.docker()
            {
                docker_quiet(&docker, &["rm", "-f", &container]);
            }
            if let Err(why) = killed {
                eprintln!("vibed: {why}");
                return Err(fail(ErrorCode::Internal, why));
            }
            let info = {
                let mut t = self.table();
                let Some(e) = t.get_mut(&key) else {
                    return Err(none());
                };
                if e.info.phase == RunPhase::Running {
                    e.info.phase = RunPhase::Stopped;
                    e.info.ended = Some(RunEnd::Stopped);
                }
                e.info.clone()
            };
            self.publish(&info);
            return Ok(info);
        }
        self.table()
            .get(&key)
            .map(|e| e.info.clone())
            .ok_or_else(none)
    }

    /// The session ended: stop its run and remove its network (blocking).
    pub fn end_session(&self, session_id: &str) {
        let key = run_key(&RunScope::session(session_id));
        let df_tag = self.table().get(&key).map(|e| {
            e.plan
                .dockerfile
                .as_ref()
                .map(|_| docker::dockerfile_tag(&e.container, &e.plan.target))
        });
        let Some(df_tag) = df_tag else { return };
        self.remove(&key);
        self.table().remove(&key);
        // An earlier container run of the session may have left its
        // network, even when the last run was on the host.
        if self.reaped.load(Ordering::SeqCst)
            && let Ok(docker) = self.docker()
        {
            docker_quiet(&docker, &["network", "rm", &container_name(&key)]);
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

    /// Run `run_id`'s live processes (its terminal's whole tree, orphans
    /// included) and its container's name, for the Run view's process
    /// panel (`None`: no such run).
    pub(crate) fn run_target(&self, run_id: &str) -> Option<crate::sysstats::RunTarget> {
        let container = self
            .table()
            .values()
            .find(|e| e.info.id == run_id)
            .map(|e| e.container().map(str::to_string))?;
        // Not under the table's lock: the terminals call back into it.
        let pids = self.terms.tree_pids(run_id).unwrap_or_default();
        Some(crate::sysstats::RunTarget { pids, container })
    }

    /// `docker top <container> -o <format>`: a Run container's processes
    /// (`None`: not one of the runs' containers, or Docker is missing or
    /// fails). Blocking.
    pub(crate) fn container_top(&self, container: &str, format: &str) -> Option<String> {
        let ours = self
            .table()
            .values()
            .any(|e| e.container() == Some(container));
        if !ours {
            return None;
        }
        let docker = self.docker().ok()?;
        docker_output(&docker, &["top", container, "-o", format])
    }

    /// Every run (sessions' and projects').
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

    /// The run terminal changed. Its launcher exited while what it started
    /// runs on (the terminal is held open, see
    /// [`ToolSpec::hold_while_tree`]): the run stays `Running`, noting it.
    /// The terminal exited (its whole process tree is gone): settle the
    /// run's phase.
    fn on_terminal(self: &Arc<Self>, t: ToolTerminal) {
        let SessionStatus::Exited { code } = t.status else {
            if let Ok(Some(code)) = self.terms.root_exit(&t.id) {
                self.on_launcher_exit(&t.id, code);
            }
            return;
        };
        // A container run whose `docker run` client went while the
        // container is still up stays Running until the container is gone.
        let container = {
            let table = self.table();
            table
                .values()
                .find(|e| e.info.id == t.id && e.info.phase == RunPhase::Running && !e.stopping)
                .and_then(|e| e.container().map(str::to_string))
        };
        if let Some(name) = container
            && self.container_up(&name) == Some(true)
        {
            eprintln!(
                "vibed: run {}: its docker client exited ({code:?}) but container {name} is still up",
                t.id
            );
            self.record_launcher_exit(&t.id, code);
            let me = Arc::downgrade(self);
            let id = t.id.clone();
            let spawned = std::thread::Builder::new()
                .name("vibed-run-container".into())
                .spawn(move || {
                    loop {
                        std::thread::sleep(CONTAINER_POLL);
                        let Some(me) = me.upgrade() else { return };
                        let watching = me
                            .table()
                            .values()
                            .any(|e| e.info.id == id && e.info.phase == RunPhase::Running);
                        if !watching {
                            return;
                        }
                        if me.container_up(&name) != Some(true) {
                            me.settle(&id, code);
                            return;
                        }
                    }
                });
            if spawned.is_ok() {
                return;
            }
        }
        self.settle(&t.id, code);
    }

    /// Run `id`'s terminal exited with `code` and nothing of it runs any
    /// more: settle its phase.
    fn settle(&self, id: &str, code: Option<i32>) {
        // A built client target: copy its artifacts out first, without
        // holding the table (they can be large).
        let pending = {
            let table = self.table();
            let Some(e) = table.values().find(|e| e.info.id == id) else {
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
            snapshot(id, &artifacts, &worktree, &cache, &self.opts.root)
        });
        let mut table = self.table();
        let Some(e) = table.values_mut().find(|e| e.info.id == id) else {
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
            "vibed: run {} ended: exit {code:?} -> {ended:?}{}{}{}",
            id,
            if e.info.launcher_exit.is_some() {
                " (its program outlived the launcher, now gone too)"
            } else {
                ""
            },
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
            eprintln!("vibed: run {}: {n}", id);
        }
        e.info.ended = Some(if e.stopping {
            RunEnd::Stopped
        } else if code == Some(0) && e.info.launcher_exit.is_none() {
            RunEnd::Exited { code }
        } else {
            RunEnd::Died { code }
        });
        e.info.phase = ended;
        self.publish(&e.info);
    }

    /// Run `id`'s launcher exited with `code` while the rest of its process
    /// tree runs on: keep it `Running`, and log what is left (so we learn
    /// why the launcher went away early).
    ///
    /// Nothing left (the tree emptied right after the launcher, the usual
    /// end of a run): nothing to note, the terminal's exit settles it.
    fn on_launcher_exit(&self, id: &str, code: Option<i32>) {
        // Pids, not `tree_alive`: on Linux that counts unreaped zombies.
        let pids = self.terms.tree_pids(id).unwrap_or_default();
        if pids.is_empty() || !self.record_launcher_exit(id, code) {
            return;
        }
        eprintln!(
            "vibed: run {id}: the launcher exited ({code:?}) but its program runs on: {}",
            describe_processes(&pids)
        );
    }

    /// Note on Running run `id` that its launcher exited with `code` while
    /// something of it runs on (its tree, or its container), and push it.
    /// False if it was already noted or the run isn't Running.
    fn record_launcher_exit(&self, id: &str, code: Option<i32>) -> bool {
        let mut table = self.table();
        let Some(e) = table.values_mut().find(|e| e.info.id == id) else {
            return false;
        };
        if e.info.phase != RunPhase::Running || e.info.launcher_exit.is_some() {
            return false;
        }
        e.info.launcher_exit = Some(LauncherExit { code });
        self.publish(&e.info);
        true
    }

    /// Kill run `id`'s terminal with its whole process tree, even after its
    /// launcher exited; returns once the tree is gone, else an error
    /// naming the survivors (blocking).
    fn kill_tree(&self, id: &str) -> Result<(), String> {
        let stopped = self.terms.stop(id);
        if self.terms.tree_alive(id).unwrap_or(false) {
            let pids = self.terms.tree_pids(id).unwrap_or_default();
            return Err(format!(
                "run {id}: these processes survived Stop: {}",
                if pids.is_empty() {
                    "(unnamed)".to_string()
                } else {
                    describe_processes(&pids)
                }
            ));
        }
        stopped.map_err(|e| format!("run {id}: {e}"))
    }

    /// Whether container `name` is up: `None` when Docker can't say
    /// (blocking).
    fn container_up(&self, name: &str) -> Option<bool> {
        let docker = self.docker().ok()?;
        // A regex; names may show with a leading `/`.
        let filter = format!("name=^/?{name}$");
        let ids = docker_output(&docker, &["ps", "-q", "--filter", &filter])?;
        Some(!ids.trim().is_empty())
    }

    /// Stop and forget the run under `key`: its terminal (with its process
    /// tree) and its container (blocking).
    fn remove(&self, key: &str) {
        let old = self.table().get_mut(key).map(|e| {
            e.stopping = true;
            (e.info.id.clone(), e.container().map(str::to_string))
        });
        if let Some((id, container)) = old {
            if let Err(why) = self.kill_tree(&id) {
                eprintln!("vibed: {why}");
            }
            if let Some(container) = container
                && let Ok(docker) = self.docker()
            {
                docker_quiet(&docker, &["rm", "-f", &container]);
            }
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

/// `pid 12 (dx), pid 34 (game)`: the live processes among `pids`, named
/// (blocking: reads the process table).
fn describe_processes(pids: &[u32]) -> String {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    let wanted: Vec<Pid> = pids.iter().map(|&p| Pid::from_u32(p)).collect();
    let mut sys = System::new();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&wanted),
        ProcessRefreshKind::new().with_cmd(UpdateKind::Always),
    );
    wanted
        .iter()
        .map(|pid| match sys.process(*pid) {
            Some(p) => {
                let cmd: Vec<String> = p
                    .cmd()
                    .iter()
                    .map(|a| a.to_string_lossy().into_owned())
                    .collect();
                let name = p.name().to_string_lossy();
                if cmd.is_empty() {
                    format!("pid {pid} ({name})")
                } else {
                    format!("pid {pid} ({name}: {})", cmd.join(" "))
                }
            }
            None => format!("pid {pid}"),
        })
        .collect::<Vec<_>>()
        .join(", ")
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

/// What [`RunProfileInfo::modules`] says about `modules`.
fn module_infos(modules: &Modules) -> Vec<RunModuleInfo> {
    modules
        .all()
        .into_iter()
        .map(|m| {
            let plugin = modules
                .plugin_modules()
                .iter()
                .find(|p| p.spec.name == m.name());
            RunModuleInfo {
                name: m.name().to_string(),
                describe: m.describe().to_string(),
                run_on: place(m.run_on()),
                plugin: plugin.map(|p| p.plugin.clone()),
                // A broken template fails the module's targets with the reason.
                params: plugin
                    .and_then(|p| p.params_with_defaults().ok())
                    .unwrap_or_default(),
            }
        })
        .collect()
}

fn place(r: RunOn) -> RunPlace {
    match r {
        RunOn::Server => RunPlace::Server,
        RunOn::Client => RunPlace::Client,
        RunOn::Host => RunPlace::Host,
    }
}

fn summary(p: &RunPlan) -> String {
    let what = match p.run_on {
        RunOn::Server | RunOn::Host => p.run.as_deref().or(p.build.as_deref()),
        RunOn::Client => p.build.as_deref(),
    }
    .and_then(|c| c.lines().last())
    .unwrap_or_default();
    let image = match p.run_on {
        RunOn::Host => "this machine",
        _ => p.dockerfile.as_deref().unwrap_or(&p.image),
    };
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

/// Where a scope's run sits in [`Runs`]: the session id, or
/// `project:<project id>` (never a session id: those have no `:`).
pub fn run_key(scope: &RunScope) -> String {
    match scope {
        RunScope::Session { session_id } => session_id.clone(),
        RunScope::Project { project_id } => format!("project:{project_id}"),
    }
}

/// The id a run's container sees (its labels, its own `/s/<id>` mount of
/// the worktree): the session id, or `project-<cache name>` for a project,
/// with no `:` (it would split a `-v` mount) and unique per project.
fn work_id(key: &str) -> String {
    match key.strip_prefix("project:") {
        Some(project_id) => format!("project-{}", cache_name(project_id)),
        None => key.to_string(),
    }
}

/// `NotFound`'s message for a scope without a run.
fn no_run(scope: &RunScope) -> &'static str {
    match scope {
        RunScope::Session { .. } => "this session has no run",
        RunScope::Project { .. } => "this project's main checkout has no run",
    }
}

fn already_starting(scope: &RunScope) -> Fail {
    fail(
        ErrorCode::Conflict,
        match scope {
            RunScope::Session { .. } => "this session's run is already starting",
            RunScope::Project { .. } => "this project's run is already starting",
        },
    )
}

/// `vibe-run-<run key>`, safe for Docker names.
fn container_name(key: &str) -> String {
    format!("vibe-run-{}", sanitize(&work_id(key)))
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

/// `[run-launch, <file>]`: how a run terminal starts (never a shell).
fn run_launch_args(file: &Path) -> Vec<String> {
    vec![
        crate::run_launch::SUBCOMMAND.to_string(),
        file.to_string_lossy().into_owned(),
    ]
}

/// `[run-launch, --host, <file>]`: how a host run terminal starts.
fn run_launch_host_args(file: &Path) -> Vec<String> {
    vec![
        crate::run_launch::SUBCOMMAND.to_string(),
        crate::run_launch::HOST_FLAG.to_string(),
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

/// Run docker, ignoring its output and outcome (killed after
/// [`DOCKER_TIMEOUT`]).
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

    /// A project's run has its own key and container, never a session's,
    /// and its container id has no `:` (it would split a `-v` mount).
    #[test]
    fn project_runs_have_their_own_key_and_container() {
        let sid = "0d7c3a52-1b1e-4c8e-9f37-2d1f5b6a7c80";
        let session = RunScope::session(sid);
        let project = RunScope::project("My App:2");
        assert_eq!(run_key(&session), sid);
        assert_eq!(run_key(&project), "project:My App:2");
        assert_eq!(work_id(sid), sid);
        assert_eq!(container_name(sid), format!("vibe-run-{sid}"));
        let id = work_id(&run_key(&project));
        assert!(id.starts_with("project-my-app-2-"), "{id}");
        assert!(!id.contains(':'));
        let name = container_name(&run_key(&project));
        assert_eq!(name, format!("vibe-run-{id}"));
        assert_ne!(
            name,
            container_name(&run_key(&RunScope::project("my-app-2")))
        );
    }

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
