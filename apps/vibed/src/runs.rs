//! The Run button: each session builds and runs its worktree in a Docker
//! container (see `vibe_run`).
//!
//! A run is a PTY ("run terminal", id `run-…`, attached like a session)
//! running the shell script `vibe_run::docker::script` writes, so clients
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

use std::collections::BTreeMap;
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
        });
        let weak = Arc::downgrade(&runs);
        runs.terms.set_on_exit(move |t| {
            if let Some(r) = Weak::upgrade(&weak) {
                r.on_terminal(t);
            }
        });
        runs
    }

    fn table(&self) -> MutexGuard<'_, BTreeMap<String, Entry>> {
        self.table.lock().unwrap_or_else(|e| e.into_inner())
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

        if !self.reaped.swap(true, Ordering::SeqCst) {
            self.reap(&docker);
        }
        self.remove(session_id, &docker);

        let io = |e: std::io::Error| fail(ErrorCode::Io, e.to_string());
        let cache = self.opts.root.join(sanitize(project_id));
        for d in CACHE_SUBDIRS {
            std::fs::create_dir_all(cache.join(d)).map_err(io)?;
        }
        let images = self.opts.root.join("images");
        if let Some((tag, dockerfile)) = docker::derived_image(&plan) {
            let dir = images.join(tag.rsplit(':').next().unwrap_or_default());
            std::fs::create_dir_all(&dir).map_err(io)?;
            std::fs::write(dir.join("Dockerfile"), dockerfile).map_err(io)?;
        }
        let ports = plan
            .ports
            .iter()
            .map(|p| free_port().map(|h| (h, p.port)))
            .collect::<std::io::Result<Vec<_>>>()
            .map_err(io)?;
        let name = container_name(session_id);
        // SAFETY: getuid/getgid have no preconditions and cannot fail.
        let user = unsafe { (libc::getuid(), libc::getgid()) };
        let sandbox = Sandbox {
            docker: &docker,
            container: &name,
            network: &name,
            owner: &self.opts.owner,
            session_id,
            worktree,
            cache: &cache,
            images: &images,
            user: Some(user),
            cpus: self.opts.cpus.clone(),
            memory: self.opts.memory.clone(),
            ports: &ports,
        };
        let script = docker::script(&plan, &sandbox)
            .ok_or_else(|| fail(ErrorCode::InvalidRequest, "the target has nothing to run"))?;
        let title = format!("Run {target}");
        let args = ["-c".to_string(), script];
        let term = self
            .terms
            .start(ToolSpec {
                title: &title,
                program: Path::new("/bin/sh"),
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
        self.publish(&info);
        Ok(info)
    }

    /// Stop the session's run (blocking). `NotFound` when it has none.
    pub fn stop(&self, session_id: &str) -> Result<RunInfo, Fail> {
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
            if let Ok(docker) = self.docker() {
                docker_quiet(&docker, &["rm", "-f", &container]);
            }
            let _ = self.terms.stop(&id);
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
        if self.table().contains_key(session_id) {
            self.remove(session_id, &docker);
            self.table().remove(session_id);
            docker_quiet(&docker, &["network", "rm", &container_name(session_id)]);
        }
    }

    /// Every session's run.
    pub fn list(&self) -> Vec<RunInfo> {
        self.table().values().map(|e| e.info.clone()).collect()
    }

    /// Up to [`UPDATE_CHUNK`] bytes of artifact `index` of run `run_id`
    /// from `offset`, and its size (blocking).
    pub fn chunk(&self, run_id: &str, index: u32, offset: u64) -> Result<(Vec<u8>, u64), Fail> {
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
        let mut changed = Vec::new();
        for (sid, host) in &todo {
            let addr = SocketAddr::from(([127, 0, 0, 1], *host));
            if TcpStream::connect_timeout(&addr, PROBE_TIMEOUT).is_ok() {
                let mut t = self.table();
                if let Some(e) = t.get_mut(sid) {
                    if let Some(p) = e.info.ports.iter_mut().find(|p| p.host == *host) {
                        p.ready = true;
                    }
                    changed.push(e.info.clone());
                }
            }
        }
        for info in &changed {
            self.publish(info);
        }
        todo.len() > changed.len()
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
        let info = {
            let mut table = self.table();
            let Some(e) = table.values_mut().find(|e| e.info.id == t.id) else {
                return;
            };
            if e.info.phase != RunPhase::Running {
                return;
            }
            e.info.phase = if e.stopping {
                RunPhase::Stopped
            } else if code != Some(0) {
                RunPhase::Failed { code }
            } else if e.plan.run_on == RunOn::Client {
                match snapshot(e, &self.opts.root) {
                    Ok((files, artifacts)) => {
                        e.artifact_files = files;
                        e.info.artifacts = artifacts;
                        RunPhase::Ready
                    }
                    Err(why) => {
                        e.info.note = Some(why);
                        RunPhase::Failed { code: None }
                    }
                }
            } else {
                RunPhase::Succeeded
            };
            e.info.clone()
        };
        self.publish(&info);
    }

    /// Stop and forget the session's container (blocking).
    fn remove(&self, session_id: &str, docker: &Path) {
        let old = self.table().get_mut(session_id).map(|e| {
            e.stopping = true;
            (e.info.id.clone(), e.container.clone())
        });
        if let Some((id, container)) = old {
            docker_quiet(docker, &["rm", "-f", &container]);
            let _ = self.terms.stop(&id);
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
/// `<root>/artifacts/<run id>/`, hashing them on the way.
fn snapshot(e: &Entry, root: &Path) -> Result<(Vec<PathBuf>, Vec<RunArtifact>), String> {
    let dir = root.join("artifacts").join(&e.info.id);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let mut files = Vec::new();
    let mut artifacts = Vec::new();
    for a in &e.plan.artifacts {
        let src = host_path(a, &e.worktree, &e.cache)
            .ok_or_else(|| format!("artifact {a} is outside the mounts"))?;
        let name = src
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .ok_or_else(|| format!("artifact {a} has no file name"))?;
        let dest = dir.join(&name);
        let mut input = std::fs::File::open(&src)
            .map_err(|err| format!("artifact {a} wasn't built ({}): {err}", src.display()))?;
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
    fn names_are_docker_safe() {
        assert_eq!(
            container_name("7530E3C8-f800_46c2"),
            "vibe-run-7530e3c8-f800-46c2"
        );
    }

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
