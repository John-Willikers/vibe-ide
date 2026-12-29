//! Server load and Vibe's share of it, for the GUI's system pill
//! ([`ServerMsg::SystemStats`](vibe_proto::ServerMsg::SystemStats)).
//!
//! Nothing is sampled until a connection watches
//! ([`ClientMsg::WatchSystem`](vibe_proto::ClientMsg::WatchSystem)): two
//! threads start on the first [`SysStats::watch`] and then idle on a
//! condvar whenever no [`Watch`] is alive, dropping what they keep.
//!
//! - The sampler thread refreshes one `sysinfo::System` every
//!   [`SAMPLE_EVERY`] (CPU % needs two refreshes, so it stays alive while
//!   watched): host totals, and the daemon's process tree grouped by
//!   session ([`group_tree`]). A process belongs to the session named by
//!   the `VIBE_SESSION_ID` its subtree root (a direct child of the daemon)
//!   was started with; the environments are read once per pid.
//! - The Docker thread asks for this daemon's Run containers every
//!   [`DOCKER_EVERY`] (`docker stats --no-stream` takes a second or two),
//!   only while a run is active; the sampler attaches its latest answer.
//!
//! A connection can also watch one run
//! ([`ClientMsg::WatchRun`](vibe_proto::ClientMsg::WatchRun),
//! [`SysStats::watch_run`]): each sample then also lists that run's
//! processes ([`run`]), the pids its terminal's process tree has. A
//! container run's container isn't in that tree: the Docker thread also
//! lists its processes (`docker top`), and its sample carries them with
//! the container's `docker stats` figures. Watching only host runs
//! doesn't call Docker.

mod run;

pub(crate) use run::RunTarget;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Once, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use sysinfo::{Disks, Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
use tokio::sync::watch;
use vibe_core::sessions::ENV_SESSION_ID;
use vibe_proto::{
    ContainerStat, DiskStats, HostStats, ProcGroup, ProcGroupKind, ProcStat, RunContainer, RunProc,
    RunProcesses, SystemStats,
};

/// How often a watched daemon samples.
pub const SAMPLE_EVERY: Duration = Duration::from_secs(2);
/// How often the Run containers are asked for (while a run is active).
pub const DOCKER_EVERY: Duration = Duration::from_secs(5);
/// How long an idle thread sleeps before checking the daemon is still there.
const IDLE_CHECK: Duration = Duration::from_secs(30);
/// Processes listed in [`SystemStats::top`].
pub const TOP_PROCS: usize = 5;

/// Where the sampler gets what isn't in the process table.
pub(crate) trait Source: Send + Sync {
    /// A session's title or branch, for display.
    fn session_label(&self, session_id: &str) -> Option<String>;
    /// This daemon's Run containers' raw `docker ps` and `docker stats`
    /// output (`{{json .}}` lines), or `None` when no run is active or
    /// Docker is missing. Blocking (seconds).
    fn docker_stats(&self) -> Option<(String, String)>;
    /// A path on the filesystem whose usage is reported.
    fn disk_path(&self) -> PathBuf;
    /// Run `run_id`'s processes and container (`None`: no such run).
    fn run_target(&self, run_id: &str) -> Option<RunTarget>;
    /// `docker top <container> -o` [`run::TOP_FORMAT`] output (`None`:
    /// Docker is missing or fails). Blocking.
    fn docker_top(&self, container: &str) -> Option<String>;
}

/// The daemon's sampler (see the module docs).
pub(crate) struct SysStats {
    inner: Arc<Inner>,
}

struct Inner {
    watchers: Mutex<Watchers>,
    wake: Condvar,
    tx: watch::Sender<Option<Arc<SystemStats>>>,
    containers: Mutex<Vec<ContainerStat>>,
    /// The processes of watched runs' containers, by container name.
    tops: Mutex<HashMap<String, Vec<RunProc>>>,
    /// Host memory and cores of the last sample (to read `docker stats`).
    machine: Mutex<(u64, u32)>,
    source: Box<dyn Source>,
    started: Once,
}

/// Who watches what.
#[derive(Default)]
struct Watchers {
    /// [`Watch`]es alive.
    system: usize,
    /// Watched runs by id: their [`RunWatch`]es alive and channel.
    runs: HashMap<String, RunWatchers>,
}

struct RunWatchers {
    n: usize,
    tx: watch::Sender<Option<Arc<RunProcesses>>>,
}

impl Watchers {
    fn any(&self) -> bool {
        self.system > 0 || !self.runs.is_empty()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A live subscription: samples flow while at least one is alive.
pub(crate) struct Watch {
    inner: Arc<Inner>,
    pub rx: watch::Receiver<Option<Arc<SystemStats>>>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        let mut w = lock(&self.inner.watchers);
        w.system = w.system.saturating_sub(1);
        self.inner.wake.notify_all();
    }
}

/// A live subscription to one run's processes: they are sampled while at
/// least one is alive for the run.
pub(crate) struct RunWatch {
    inner: Arc<Inner>,
    run_id: String,
    pub rx: watch::Receiver<Option<Arc<RunProcesses>>>,
}

impl Drop for RunWatch {
    fn drop(&mut self) {
        let mut w = lock(&self.inner.watchers);
        if let Some(r) = w.runs.get_mut(&self.run_id) {
            r.n = r.n.saturating_sub(1);
            if r.n == 0 {
                w.runs.remove(&self.run_id);
            }
        }
        self.inner.wake.notify_all();
    }
}

impl SysStats {
    pub fn new(source: Box<dyn Source>) -> Self {
        Self {
            inner: Arc::new(Inner {
                watchers: Mutex::new(Watchers::default()),
                wake: Condvar::new(),
                tx: watch::Sender::new(None),
                containers: Mutex::new(Vec::new()),
                tops: Mutex::new(HashMap::new()),
                machine: Mutex::new((0, 1)),
                source,
                started: Once::new(),
            }),
        }
    }

    /// Start receiving samples (the latest one first, when sampling is
    /// already going).
    pub fn watch(&self) -> Watch {
        let inner = &self.inner;
        self.start();
        lock(&inner.watchers).system += 1;
        inner.wake.notify_all();
        Watch {
            inner: Arc::clone(inner),
            rx: inner.tx.subscribe(),
        }
    }

    /// Start receiving samples of run `run_id`'s processes (the latest one
    /// first, when someone already watches it).
    pub fn watch_run(&self, run_id: &str) -> RunWatch {
        let inner = &self.inner;
        self.start();
        let rx = {
            let mut w = lock(&inner.watchers);
            let r = w
                .runs
                .entry(run_id.to_string())
                .or_insert_with(|| RunWatchers {
                    n: 0,
                    tx: watch::Sender::new(None),
                });
            r.n += 1;
            r.tx.subscribe()
        };
        inner.wake.notify_all();
        RunWatch {
            inner: Arc::clone(inner),
            run_id: run_id.to_string(),
            rx,
        }
    }

    fn start(&self) {
        let inner = &self.inner;
        inner.started.call_once(|| {
            let weak = Arc::downgrade(inner);
            spawn("vibed-sysstats", move || sample_loop(weak));
            let weak = Arc::downgrade(inner);
            spawn("vibed-sysstats-docker", move || docker_loop(weak));
        });
    }
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) {
    if let Err(e) = std::thread::Builder::new().name(name.into()).spawn(f) {
        eprintln!("vibed: could not start {name}: {e}");
    }
}

impl Inner {
    /// Wait until watched (true), or for [`IDLE_CHECK`] (false).
    fn wait_watched(&self) -> bool {
        let w = lock(&self.watchers);
        let (w, _) = self
            .wake
            .wait_timeout_while(w, IDLE_CHECK, |w| !w.any())
            .unwrap_or_else(|e| e.into_inner());
        w.any()
    }

    /// Someone watches the system or a run.
    fn watched(&self) -> bool {
        lock(&self.watchers).any()
    }

    fn system_watched(&self) -> bool {
        lock(&self.watchers).system > 0
    }

    /// Container `name`'s latest figures (`None`: not running, or not
    /// seen yet).
    fn run_container(&self, name: &str) -> Option<RunContainer> {
        let c = lock(&self.containers)
            .iter()
            .find(|c| c.name == name)
            .cloned()?;
        Some(RunContainer {
            procs: lock(&self.tops).get(name).cloned().unwrap_or_default(),
            name: c.name,
            cpu_bp: c.cpu_bp,
            mem: c.mem,
            mem_limit: c.mem_limit,
        })
    }

    /// The watched runs and their channels.
    fn watched_runs(&self) -> Vec<(String, watch::Sender<Option<Arc<RunProcesses>>>)> {
        lock(&self.watchers)
            .runs
            .iter()
            .map(|(id, r)| (id.clone(), r.tx.clone()))
            .collect()
    }
}

fn sample_loop(weak: Weak<Inner>) {
    let mut sampler: Option<Sampler> = None;
    loop {
        let Some(inner) = weak.upgrade() else { return };
        if !inner.watched() {
            if sampler.take().is_some() {
                inner.tx.send_replace(None);
            }
            if !inner.wait_watched() {
                continue;
            }
        }
        let s = sampler.get_or_insert_with(|| {
            let mut s = Sampler::new();
            s.refresh();
            std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
            s
        });
        s.refresh();
        *lock(&inner.machine) = (s.sys.total_memory(), s.cores());
        if inner.system_watched() {
            let mut stats = s.system_stats(std::process::id(), inner.source.as_ref());
            stats.containers = lock(&inner.containers).clone();
            inner.tx.send_replace(Some(Arc::new(stats)));
        } else if inner.tx.borrow().is_some() {
            inner.tx.send_replace(None);
        }
        let runs = inner.watched_runs();
        let targets: Vec<Option<RunTarget>> = runs
            .iter()
            .map(|(id, _)| inner.source.run_target(id))
            .collect();
        s.learn_commands(targets.iter().flatten());
        let at = now_ms();
        for ((id, tx), target) in runs.iter().zip(&targets) {
            let container = target
                .as_ref()
                .and_then(|t| t.container.as_deref())
                .and_then(|name| inner.run_container(name));
            let sample = run::sample(
                &s.sys,
                s.cores(),
                &s.commands,
                id,
                target.as_ref(),
                container,
                at,
            );
            tx.send_replace(Some(Arc::new(sample)));
        }
        drop(inner);
        std::thread::sleep(SAMPLE_EVERY);
    }
}

fn docker_loop(weak: Weak<Inner>) {
    loop {
        let Some(inner) = weak.upgrade() else { return };
        if !inner.watched() {
            lock(&inner.containers).clear();
            lock(&inner.tops).clear();
            if !inner.wait_watched() {
                continue;
            }
        }
        let (mem_total, cores) = *lock(&inner.machine);
        if mem_total == 0 {
            // No sample yet: `docker stats` can't be read without cores.
            drop(inner);
            std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
            continue;
        }
        // The containers of the watched runs that have one.
        let watched: Vec<String> = inner
            .watched_runs()
            .iter()
            .filter_map(|(id, _)| inner.source.run_target(id)?.container)
            .collect();
        if !inner.system_watched() && watched.is_empty() {
            // Only host runs are watched: no need for Docker.
            lock(&inner.containers).clear();
            lock(&inner.tops).clear();
            drop(inner);
            std::thread::sleep(DOCKER_EVERY);
            continue;
        }
        let found = inner.source.docker_stats().map(|(ps, stats)| {
            containers(&ps, &stats, cores, mem_total, |id| {
                inner.source.session_label(id)
            })
        });
        let found = found.unwrap_or_default();
        let tops: HashMap<String, Vec<RunProc>> = watched
            .into_iter()
            // Only a running container has processes to list.
            .filter(|name| found.iter().any(|c| &c.name == name))
            .filter_map(|name| {
                let out = inner.source.docker_top(&name)?;
                Some((name, run::parse_top(&out, cores, now_ms() / 1000)))
            })
            .collect();
        if inner.watched() {
            *lock(&inner.containers) = found;
            *lock(&inner.tops) = tops;
        }
        drop(inner);
        std::thread::sleep(DOCKER_EVERY);
    }
}

/// Unix milliseconds.
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// What the sampler keeps between samples.
struct Sampler {
    sys: System,
    disks: Disks,
    /// The session each pid was started for (`None`: not a session's).
    sessions: HashMap<u32, Option<String>>,
    /// Watched runs' processes' command lines.
    commands: run::Commands,
}

fn process_kind() -> ProcessRefreshKind {
    ProcessRefreshKind::new().with_cpu().with_memory()
}

impl Sampler {
    fn new() -> Self {
        // Don't keep a `stat` file open per process on the server.
        sysinfo::set_open_files_limit(0);
        Self {
            sys: System::new(),
            disks: Disks::new_with_refreshed_list(),
            sessions: HashMap::new(),
            commands: run::Commands::default(),
        }
    }

    fn cores(&self) -> u32 {
        self.sys.cpus().len().max(1) as u32
    }

    /// Read the command lines of the runs' new processes.
    fn learn_commands<'a>(&mut self, targets: impl Iterator<Item = &'a RunTarget>) {
        let pids: HashSet<u32> = targets.flat_map(|t| t.pids.iter().copied()).collect();
        self.commands.learn(&self.sys, &pids);
    }

    fn refresh(&mut self) {
        self.sys.refresh_cpu_usage();
        self.sys.refresh_memory();
        self.sys
            .refresh_processes_specifics(ProcessesToUpdate::All, process_kind());
    }

    /// The system pill's sample, from the last [`Self::refresh`].
    fn system_stats(&mut self, root: u32, source: &dyn Source) -> SystemStats {
        self.disks.refresh();
        let sys = &self.sys;
        let cores = self.cores();
        let procs: Vec<Proc> = sys
            .processes()
            .values()
            // Linux lists threads too.
            .filter(|p| p.thread_kind().is_none())
            .map(|p| Proc {
                pid: p.pid().as_u32(),
                parent: p.parent().map(|p| p.as_u32()),
                name: p.name().to_string_lossy().into_owned(),
                cpu_bp: cpu_bp(p.cpu_usage(), cores),
                rss: p.memory(),
            })
            .collect();
        self.learn_sessions(root, &procs);
        let sys = &self.sys;
        let sessions = &self.sessions;
        let (groups, top) = group_tree(
            root,
            &procs,
            |pid| sessions.get(&pid).cloned().flatten(),
            |id| source.session_label(id),
        );
        let load = System::load_average();
        let load_avg = (cfg!(unix)).then(|| {
            [load.one, load.five, load.fifteen].map(|l| (l * 100.0).round().max(0.0) as u32)
        });
        let host = HostStats {
            cpu_bp: (sys.global_cpu_usage() * 100.0).round().clamp(0.0, 10000.0) as u32,
            cores,
            load_avg,
            mem_total: sys.total_memory(),
            mem_used: sys.used_memory(),
            swap_total: sys.total_swap(),
            swap_used: sys.used_swap(),
            disk: disk_of(&self.disks, &source.disk_path()),
        };
        SystemStats {
            sampled_at: now_ms(),
            host,
            groups,
            top,
            containers: Vec::new(),
        }
    }

    /// Read `VIBE_SESSION_ID` of the daemon's children not seen yet (a
    /// separate `System`: refreshing the main one twice would spoil CPU %),
    /// and forget pids that are gone.
    fn learn_sessions(&mut self, root: u32, procs: &[Proc]) {
        let live: HashSet<u32> = procs.iter().map(|p| p.pid).collect();
        self.sessions.retain(|pid, _| live.contains(pid));
        let new: Vec<Pid> = procs
            .iter()
            .filter(|p| p.parent == Some(root) && !self.sessions.contains_key(&p.pid))
            .map(|p| Pid::from_u32(p.pid))
            .collect();
        if new.is_empty() {
            return;
        }
        let mut envs = System::new();
        envs.refresh_processes_specifics(
            ProcessesToUpdate::Some(&new),
            ProcessRefreshKind::new().with_environ(UpdateKind::Always),
        );
        let prefix = format!("{ENV_SESSION_ID}=");
        for pid in new {
            let session = envs.process(pid).and_then(|p| {
                p.environ().iter().find_map(|kv| {
                    kv.to_str()
                        .and_then(|kv| kv.strip_prefix(&prefix))
                        .filter(|id| !id.is_empty())
                        .map(str::to_string)
                })
            });
            self.sessions.insert(pid.as_u32(), session);
        }
    }
}

/// `sysinfo`'s per-process CPU (% of one core) as basis points of the
/// whole machine.
fn cpu_bp(percent_of_core: f32, cores: u32) -> u32 {
    (f64::from(percent_of_core) * 100.0 / f64::from(cores.max(1)))
        .round()
        .clamp(0.0, 10000.0) as u32
}

/// The filesystem holding `path`: the disk with the longest mount point
/// above it. (Windows: without the `\\?\` of a canonical path, or no
/// `C:\` mount point would be above it.)
fn disk_of(disks: &Disks, path: &Path) -> Option<DiskStats> {
    let path = crate::platform::canonical(path).unwrap_or_else(|_| path.to_path_buf());
    disks
        .list()
        .iter()
        .filter(|d| path.starts_with(d.mount_point()))
        .max_by_key(|d| d.mount_point().as_os_str().len())
        .map(|d| DiskStats {
            mount: d.mount_point().to_string_lossy().into_owned(),
            total: d.total_space(),
            used: d.total_space().saturating_sub(d.available_space()),
        })
}

/// One process of the table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Proc {
    pub pid: u32,
    pub parent: Option<u32>,
    pub name: String,
    pub cpu_bp: u32,
    pub rss: u64,
}

/// `root` and its descendants in `procs`, grouped: `root` itself
/// ([`ProcGroupKind::Daemon`]), then one group per session (the subtree
/// of each child of `root` that `session_of` names, ordered by label),
/// then the rest ([`ProcGroupKind::Other`], left out when empty). Also
/// the [`TOP_PROCS`] largest processes by resident memory.
pub(crate) fn group_tree(
    root: u32,
    procs: &[Proc],
    session_of: impl Fn(u32) -> Option<String>,
    label_of: impl Fn(&str) -> Option<String>,
) -> (Vec<ProcGroup>, Vec<ProcStat>) {
    let mut children: HashMap<u32, Vec<&Proc>> = HashMap::new();
    for p in procs {
        if let Some(parent) = p.parent.filter(|&parent| parent != p.pid) {
            children.entry(parent).or_default().push(p);
        }
    }
    let Some(me) = procs.iter().find(|p| p.pid == root) else {
        return (Vec::new(), Vec::new());
    };
    let mut daemon = group(ProcGroupKind::Daemon, "vibed".into());
    add(&mut daemon, me);
    let mut sessions: HashMap<String, ProcGroup> = HashMap::new();
    let mut other = group(ProcGroupKind::Other, "Other".into());
    let mut seen = HashSet::from([root]);
    let mut tree = vec![me];
    for child in children.get(&root).into_iter().flatten() {
        let g = match session_of(child.pid) {
            Some(id) => sessions.entry(id.clone()).or_insert_with(|| {
                let label = label_of(&id).unwrap_or_else(|| short_id(&id));
                group(ProcGroupKind::Session { session_id: id }, label)
            }),
            None => &mut other,
        };
        // Depth-first over the child's subtree; `seen` guards against a
        // table with cycles (pids reused mid-scan).
        let mut stack = vec![*child];
        while let Some(p) = stack.pop() {
            if !seen.insert(p.pid) {
                continue;
            }
            add(g, p);
            tree.push(p);
            stack.extend(children.get(&p.pid).into_iter().flatten());
        }
    }
    let mut sessions: Vec<ProcGroup> = sessions.into_values().collect();
    sessions.sort_by(|a, b| a.label.cmp(&b.label));
    let mut groups = vec![daemon];
    groups.extend(sessions);
    if other.procs > 0 {
        groups.push(other);
    }
    tree.sort_by(|a, b| b.rss.cmp(&a.rss).then(a.pid.cmp(&b.pid)));
    let top = tree
        .into_iter()
        .take(TOP_PROCS)
        .map(|p| ProcStat {
            pid: p.pid,
            name: p.name.clone(),
            cpu_bp: p.cpu_bp,
            rss: p.rss,
        })
        .collect();
    (groups, top)
}

fn group(kind: ProcGroupKind, label: String) -> ProcGroup {
    ProcGroup {
        kind,
        label,
        cpu_bp: 0,
        rss: 0,
        procs: 0,
    }
}

fn add(g: &mut ProcGroup, p: &Proc) {
    g.cpu_bp = g.cpu_bp.saturating_add(p.cpu_bp);
    g.rss = g.rss.saturating_add(p.rss);
    g.procs += 1;
}

fn short_id(id: &str) -> String {
    format!("session {}", id.chars().take(8).collect::<String>())
}

// ---- docker -----------------------------------------------------------------

/// A line of `docker ps --format '{{json .}}'`.
#[derive(Deserialize)]
struct PsLine {
    #[serde(rename = "ID", default)]
    id: String,
    #[serde(rename = "Names", default)]
    names: String,
    /// `k=v,k=v`.
    #[serde(rename = "Labels", default)]
    labels: String,
}

/// A line of `docker stats --no-stream --format '{{json .}}'`.
#[derive(Deserialize)]
struct StatsLine {
    #[serde(rename = "ID", default)]
    id: String,
    #[serde(rename = "Name", default)]
    name: String,
    /// `12.34%` of one core.
    #[serde(rename = "CPUPerc", default)]
    cpu: String,
    /// `3.5MiB / 7.668GiB`.
    #[serde(rename = "MemUsage", default)]
    mem: String,
}

/// The Run containers from `docker ps` and `docker stats` output (JSON
/// lines), each tied to its session by the `vibe.run.session` label and
/// labeled with `label_of`. CPU is turned into basis points of the
/// machine (`cores`); a container without a memory limit reports the
/// host's memory, else `mem_total`. Lines that don't parse are skipped.
pub(crate) fn containers(
    ps: &str,
    stats: &str,
    cores: u32,
    mem_total: u64,
    label_of: impl Fn(&str) -> Option<String>,
) -> Vec<ContainerStat> {
    let sessions: HashMap<String, Option<String>> = json_lines::<PsLine>(ps)
        .flat_map(|l| {
            let session = l.labels.split(',').find_map(|kv| {
                kv.strip_prefix(vibe_run::docker::SESSION_LABEL)
                    .and_then(|v| v.strip_prefix('='))
                    .map(str::to_string)
            });
            [(l.id, session.clone()), (l.names, session)]
        })
        .collect();
    let mut out: Vec<ContainerStat> = json_lines::<StatsLine>(stats)
        .map(|l| {
            let session_id = sessions
                .get(&l.id)
                .or_else(|| sessions.get(&l.name))
                .cloned()
                .flatten();
            let label = session_id
                .as_deref()
                .and_then(&label_of)
                .unwrap_or_else(|| l.name.clone());
            let (mem, limit) = l
                .mem
                .split_once('/')
                .map(|(used, limit)| (parse_size(used), parse_size(limit)))
                .unwrap_or((None, None));
            let cpu = l.cpu.trim().trim_end_matches('%').trim();
            ContainerStat {
                name: l.name,
                session_id,
                label,
                cpu_bp: cpu.parse::<f32>().map_or(0, |c| cpu_bp(c, cores)),
                mem: mem.unwrap_or(0),
                mem_limit: limit.filter(|&l| l > 0).unwrap_or(mem_total),
            }
        })
        .collect();
    out.sort_by(|a, b| a.label.cmp(&b.label).then(a.name.cmp(&b.name)));
    out
}

fn json_lines<'a, T: serde::de::DeserializeOwned + 'a>(s: &'a str) -> impl Iterator<Item = T> + 'a {
    s.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .filter_map(|l| serde_json::from_str(l).ok())
}

/// `3.5MiB`, `7.668GiB`, `512kB`, `0B` in bytes (`None`: `--` and other
/// non-sizes).
fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let split = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let num: f64 = num.parse().ok()?;
    let mult: f64 = match unit.trim() {
        "B" | "" => 1.0,
        "KiB" => 1024.0,
        "MiB" => 1024.0 * 1024.0,
        "GiB" => 1024.0 * 1024.0 * 1024.0,
        "TiB" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        "kB" | "KB" => 1e3,
        "MB" => 1e6,
        "GB" => 1e9,
        "TB" => 1e12,
        _ => return None,
    };
    Some((num * mult).round() as u64)
}

/// The daemon's [`Source`]: sessions for labels, runs for Docker.
pub(crate) struct ServerSource {
    pub sessions: Arc<vibe_core::SessionManager>,
    pub runs: Arc<crate::runs::Runs>,
    pub projects_root: PathBuf,
}

impl Source for ServerSource {
    fn session_label(&self, session_id: &str) -> Option<String> {
        let s = self.sessions.get(session_id).ok()?;
        Some(s.title.filter(|t| !t.trim().is_empty()).unwrap_or(s.branch))
    }

    fn docker_stats(&self) -> Option<(String, String)> {
        self.runs.container_stats()
    }

    fn disk_path(&self) -> PathBuf {
        self.projects_root.clone()
    }

    fn run_target(&self, run_id: &str) -> Option<RunTarget> {
        self.runs.run_target(run_id)
    }

    fn docker_top(&self, container: &str) -> Option<String> {
        self.runs.container_top(container, run::TOP_FORMAT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(pid: u32, parent: Option<u32>, name: &str, cpu_bp: u32, rss: u64) -> Proc {
        Proc {
            pid,
            parent,
            name: name.into(),
            cpu_bp,
            rss,
        }
    }

    #[test]
    fn groups_the_tree_by_session() {
        let procs = vec![
            p(1, None, "init", 0, 1),
            p(100, Some(1), "vibed", 10, 40),
            // Session a: agent + a tool it runs.
            p(200, Some(100), "claude", 500, 300),
            p(201, Some(200), "cargo", 2000, 100),
            // Session b: a terminal shell.
            p(300, Some(100), "bash", 0, 5),
            // A setup terminal: no session.
            p(400, Some(100), "gh", 1, 20),
            // Not ours.
            p(500, Some(1), "postgres", 900, 1000),
            p(501, Some(500), "postgres", 1, 900),
        ];
        let session_of = |pid| match pid {
            200 => Some("a".to_string()),
            300 => Some("b".to_string()),
            _ => None,
        };
        let label_of = |id: &str| (id == "a").then(|| "fix-login".to_string());
        let (groups, top) = group_tree(100, &procs, session_of, label_of);
        assert_eq!(
            groups,
            vec![
                ProcGroup {
                    kind: ProcGroupKind::Daemon,
                    label: "vibed".into(),
                    cpu_bp: 10,
                    rss: 40,
                    procs: 1,
                },
                ProcGroup {
                    kind: ProcGroupKind::Session {
                        session_id: "a".into()
                    },
                    label: "fix-login".into(),
                    cpu_bp: 2500,
                    rss: 400,
                    procs: 2,
                },
                ProcGroup {
                    kind: ProcGroupKind::Session {
                        session_id: "b".into()
                    },
                    label: "session b".into(),
                    cpu_bp: 0,
                    rss: 5,
                    procs: 1,
                },
                ProcGroup {
                    kind: ProcGroupKind::Other,
                    label: "Other".into(),
                    cpu_bp: 1,
                    rss: 20,
                    procs: 1,
                },
            ]
        );
        let top: Vec<u32> = top.iter().map(|t| t.pid).collect();
        assert_eq!(top, vec![200, 201, 100, 400, 300]);
    }

    #[test]
    fn survives_cycles_and_a_missing_root() {
        let procs = vec![
            p(100, Some(100), "vibed", 0, 1),
            p(200, Some(300), "a", 0, 1),
            p(300, Some(200), "b", 0, 1),
            p(201, Some(100), "c", 0, 1),
        ];
        let (groups, _) = group_tree(100, &procs, |_| None, |_| None);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[1].procs, 1);
        let (groups, top) = group_tree(7, &procs, |_| None, |_| None);
        assert!(groups.is_empty() && top.is_empty());
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("0B"), Some(0));
        assert_eq!(parse_size("3.5MiB"), Some(3_670_016));
        assert_eq!(parse_size(" 7.668GiB"), Some(8_233_452_306));
        assert_eq!(parse_size("512kB"), Some(512_000));
        assert_eq!(parse_size("1.2GB"), Some(1_200_000_000));
        assert_eq!(parse_size("--"), None);
        assert_eq!(parse_size("12XB"), None);
    }

    #[test]
    fn cpu_is_a_share_of_the_machine() {
        assert_eq!(cpu_bp(100.0, 4), 2500);
        assert_eq!(cpu_bp(400.0, 4), 10000);
        assert_eq!(cpu_bp(12.34, 1), 1234);
        assert_eq!(cpu_bp(-1.0, 0), 0);
    }

    #[test]
    fn parses_docker_stats() {
        let ps = r#"{"Command":"\"sh -c 'cargo run'\"","CreatedAt":"2026-12-22 10:00:00 -0600 CST","ID":"0123456789ab","Image":"rust:1","Labels":"vibe.run.owner=abc123,vibe.run.session=s-1","LocalVolumes":"0","Mounts":"","Names":"vibe-run-s-1","Networks":"vibe-run-s-1","Ports":"","RunningFor":"5 minutes ago","Size":"0B","State":"running","Status":"Up 5 minutes"}
{"ID":"ba9876543210","Labels":"vibe.run.owner=abc123","Names":"vibe-run-orphan"}
not json
"#;
        let stats = r#"{"BlockIO":"0B / 0B","CPUPerc":"150.00%","Container":"0123456789ab","ID":"0123456789ab","MemPerc":"1.50%","MemUsage":"120MiB / 7.668GiB","Name":"vibe-run-s-1","NetIO":"1kB / 2kB","PIDs":"12"}
{"BlockIO":"--","CPUPerc":"--","Container":"ba9876543210","ID":"ba9876543210","MemPerc":"--","MemUsage":"-- / --","Name":"vibe-run-orphan","NetIO":"--","PIDs":"0"}
"#;
        let got = containers(ps, stats, 4, 999, |id| {
            (id == "s-1").then(|| "fix-login".to_string())
        });
        assert_eq!(
            got,
            vec![
                ContainerStat {
                    name: "vibe-run-s-1".into(),
                    session_id: Some("s-1".into()),
                    label: "fix-login".into(),
                    cpu_bp: 3750,
                    mem: 120 << 20,
                    mem_limit: 8_233_452_306,
                },
                ContainerStat {
                    name: "vibe-run-orphan".into(),
                    session_id: None,
                    label: "vibe-run-orphan".into(),
                    cpu_bp: 0,
                    mem: 0,
                    mem_limit: 999,
                },
            ]
        );
        assert!(containers("", "", 4, 1, |_| None).is_empty());
    }

    /// No sessions; run `"r"` is `run`'s pids. With `docker`, run `"c"`
    /// is container `vibe-run-c`, running one process.
    #[derive(Default)]
    struct Fake {
        run: Arc<Mutex<Vec<u32>>>,
        docker: bool,
    }

    impl Source for Fake {
        fn session_label(&self, _: &str) -> Option<String> {
            None
        }
        fn docker_stats(&self) -> Option<(String, String)> {
            self.docker.then(|| {
                (
                    r#"{"ID":"0123456789ab","Labels":"vibe.run.session=c","Names":"vibe-run-c"}"#
                        .to_string(),
                    r#"{"CPUPerc":"10.00%","ID":"0123456789ab","MemUsage":"1MiB / 2MiB","Name":"vibe-run-c"}"#
                        .to_string(),
                )
            })
        }
        fn disk_path(&self) -> PathBuf {
            std::env::temp_dir()
        }
        fn run_target(&self, run_id: &str) -> Option<RunTarget> {
            match run_id {
                "r" => Some(RunTarget {
                    pids: lock(&self.run).clone(),
                    container: None,
                }),
                "c" if self.docker => Some(RunTarget {
                    pids: Vec::new(),
                    container: Some("vibe-run-c".into()),
                }),
                _ => None,
            }
        }
        fn docker_top(&self, container: &str) -> Option<String> {
            (self.docker && container == "vibe-run-c").then(|| {
                "PID PPID RSS %CPU ELAPSED COMMAND\n42 41 1024 10.0 5 node server.js\n".to_string()
            })
        }
    }

    /// A container run's sample carries its container's `docker stats`
    /// figures and `docker top` processes (once the Docker thread had a
    /// pass).
    #[test]
    fn samples_a_watched_container_run() {
        let stats = SysStats::new(Box::new(Fake {
            docker: true,
            ..Fake::default()
        }));
        let mut w = stats.watch_run("c");
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let c = loop {
            let s = next(&mut w.rx);
            if let Some(c) = s.container.clone() {
                assert_eq!(s.count, 1);
                assert_eq!(s.rss, 1 << 20);
                break c;
            }
            assert!(std::time::Instant::now() < deadline, "no container");
        };
        assert_eq!(
            (c.name.as_str(), c.mem, c.mem_limit),
            ("vibe-run-c", 1 << 20, 2 << 20)
        );
        assert!(c.cpu_bp > 0);
        assert_eq!(c.procs.len(), 1);
        assert_eq!((c.procs[0].pid, c.procs[0].name.as_str()), (42, "node"));
        assert_eq!(c.procs[0].command, "node server.js");
    }

    fn next<T: Clone>(rx: &mut watch::Receiver<Option<Arc<T>>>) -> Arc<T> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    rx.changed().await.unwrap();
                    if let Some(s) = rx.borrow_and_update().clone() {
                        return s;
                    }
                }
            })
            .await
            .expect("a sample")
        })
    }

    /// A watched run's processes come with their command lines, CPU and
    /// memory; an unknown run is sampled as empty; dropping the watches
    /// stops the sampler.
    #[cfg(unix)]
    #[test]
    fn samples_a_watched_run() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let me = std::process::id();
        let fake = Fake::default();
        *lock(&fake.run) = vec![me, child.id(), u32::MAX - 1];
        let stats = SysStats::new(Box::new(fake));
        let mut w = stats.watch_run("r");
        let mut unknown = stats.watch_run("nope");
        let s = next(&mut w.rx);
        assert_eq!(s.run_id, "r");
        // The pid that doesn't exist is skipped.
        let pids: Vec<u32> = s.procs.iter().map(|p| p.pid).collect();
        assert_eq!(pids, {
            let mut v = vec![me, child.id()];
            v.sort();
            v
        });
        let sleep = s.procs.iter().find(|p| p.pid == child.id()).unwrap();
        assert_eq!(sleep.name, "sleep");
        assert_eq!(sleep.command, "sleep 30");
        assert_eq!(sleep.parent, Some(me));
        assert!(sleep.started_at > 0 && sleep.rss > 0);
        assert_eq!(s.count, 2);
        assert_eq!(s.rss, s.procs.iter().map(|p| p.rss).sum::<u64>());
        assert!(s.container.is_none() && s.sampled_at > 0);
        let s = next(&mut unknown.rx);
        assert_eq!((s.run_id.as_str(), s.count), ("nope", 0));
        // Not the system pill's.
        assert!(stats.inner.tx.borrow().is_none());
        drop(w);
        drop(unknown);
        assert!(!stats.inner.watched());
        let rx = stats.watch_run("r").rx.clone();
        let _ = child.kill();
        let _ = child.wait();
        // Re-watched and dropped at once: no one left, so after a period
        // nothing new is sampled.
        std::thread::sleep(SAMPLE_EVERY * 2);
        let seen = rx.borrow().clone().map(|s| s.sampled_at);
        std::thread::sleep(SAMPLE_EVERY * 2);
        assert_eq!(rx.borrow().clone().map(|s| s.sampled_at), seen);
    }

    #[test]
    fn parses_docker_top() {
        let out = "PID                 PPID                RSS                 %CPU                ELAPSED             COMMAND
3014188             3014164             4                   0.0                 0                   sleep 30
3014200             3014188             2048                150.0               90                  /usr/local/bin/node  server.js --port 3000
garbage
";
        let procs = run::parse_top(out, 4, 1_000);
        assert_eq!(
            procs,
            vec![
                RunProc {
                    pid: 3014188,
                    parent: Some(3014164),
                    name: "sleep".into(),
                    command: "sleep 30".into(),
                    cpu_bp: 0,
                    rss: 4096,
                    started_at: 1_000,
                },
                RunProc {
                    pid: 3014200,
                    parent: Some(3014188),
                    name: "node".into(),
                    command: "/usr/local/bin/node  server.js --port 3000".into(),
                    cpu_bp: 3750,
                    rss: 2 << 20,
                    started_at: 910,
                },
            ]
        );
        assert!(run::parse_top("", 1, 0).is_empty());
    }

    /// A container counts in the totals: its memory and CPU, and its
    /// processes (or itself when they couldn't be listed).
    #[test]
    fn totals_include_the_container() {
        let proc = |pid, cpu_bp, rss| RunProc {
            pid,
            cpu_bp,
            rss,
            ..RunProc::default()
        };
        let container = RunContainer {
            name: "vibe-run-s".into(),
            cpu_bp: 100,
            mem: 1000,
            mem_limit: 5000,
            procs: Vec::new(),
        };
        let s = run::totals(
            "r".into(),
            7,
            vec![proc(1, 10, 5), proc(2, 20, 6)],
            Some(container.clone()),
        );
        assert_eq!((s.cpu_bp, s.rss, s.count), (130, 1011, 3));
        let with_procs = RunContainer {
            procs: vec![proc(9, 0, 0), proc(10, 0, 0)],
            ..container
        };
        let s = run::totals("r".into(), 7, Vec::new(), Some(with_procs));
        assert_eq!((s.cpu_bp, s.rss, s.count), (100, 1000, 2));
        let s = run::totals(
            "r".into(),
            7,
            vec![proc(1, 9000, 0), proc(2, 9000, 0)],
            None,
        );
        assert_eq!(s.cpu_bp, 10_000);
    }

    #[test]
    fn long_commands_are_cut() {
        use vibe_proto::RUN_PROC_COMMAND_MAX;
        assert_eq!(run::truncate_command("a b".into()), "a b");
        let long = "é".repeat(RUN_PROC_COMMAND_MAX);
        let cut = run::truncate_command(long);
        assert!(cut.len() <= RUN_PROC_COMMAND_MAX && cut.ends_with('…'));
    }

    /// The real sampler, end to end: watching yields samples of this
    /// process; dropping the last watch stops them.
    #[test]
    fn samples_only_while_watched() {
        let stats = SysStats::new(Box::new(Fake::default()));
        let mut w = stats.watch();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let first = rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let Some(s) = w.rx.borrow_and_update().clone() {
                        return s;
                    }
                    w.rx.changed().await.unwrap();
                }
            })
            .await
            .expect("a sample")
        });
        assert!(first.host.mem_total > 0 && first.host.cores > 0);
        assert!(first.host.mem_used <= first.host.mem_total);
        assert!(first.host.disk.is_some(), "{:?}", first.host);
        assert_eq!(first.groups[0].kind, ProcGroupKind::Daemon);
        assert!(first.groups[0].rss > 0);
        assert!(first.containers.is_empty());
        drop(w);
        // The sampler notices within a sample period and clears the value.
        let rx = stats.inner.tx.subscribe();
        let deadline = std::time::Instant::now() + SAMPLE_EVERY * 3;
        while rx.borrow().is_some() {
            assert!(std::time::Instant::now() < deadline, "still sampling");
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}
