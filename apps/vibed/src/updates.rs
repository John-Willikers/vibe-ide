//! Update fetcher: new builds of the app, from GitHub Actions, for the GUIs
//! this daemon serves.
//!
//! The repository is private and the GUI runs on another machine, but the
//! server's `gh` CLI is logged in. So the daemon does the fetching
//! (`[updates]` in `config.toml`, [`UpdaterOptions`]):
//!
//! 1. Every `interval_mins` (and when a client asks with
//!    `CheckUpdate { force: true }`), `gh run list` finds the latest runs
//!    of the workflow on the branch, finished or not. The newest one with a
//!    Windows installer artifact (`VibeIDE-Setup-<version>-x86_64.exe`,
//!    uploaded unzipped) is the latest build; its number is the CI run
//!    number the GUI was stamped with (`VIBE_BUILD`). The run's other jobs
//!    don't count: the installer job builds and smoke-tests the installer
//!    on its own, and the merged PR already passed every check, so a macOS
//!    check waiting on a runner (or a flaky test) doesn't hold it back.
//! 2. If that build is newer than the one on disk, the installer is
//!    streamed from `gh api repos/<repo>/actions/artifacts/<id>/zip` (an
//!    unzipped artifact comes back as the file itself) into
//!    `<state>/updates/<build>.partial/`, checked (size, `MZ` header, the
//!    API's sha256 digest), described in `meta.json` and renamed to
//!    `<build>/`. The newest [`UpdaterOptions::keep`] builds stay.
//!    `gh run download` is not used: a snap-packaged `gh` may not write
//!    into hidden directories such as `~/.vibe`.
//! 3. Clients get [`UpdateInfo`] for their own build and commit
//!    ([`Updater::info_for`]): whether the latest build is newer, and the
//!    release notes (merged PR titles from `gh api repos/<repo>/compare`,
//!    cached). Every state change (a check starting, download progress, a
//!    new build) is published on a watch channel ([`Updater::subscribe`])
//!    that each connection relays to its client.
//! 4. Clients download the installer one chunk per request
//!    ([`Updater::chunk`]).
//!
//! Failures (no `gh`, not logged in, offline, no installer) end up in
//! [`UpdateInfo::error`]; the last good build stays available.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use sha2::{Digest as _, Sha256};
use tokio::sync::watch;
use vibe_config::config::UpdatesConfig;
use vibe_proto::{ErrorCode, UPDATE_CHUNK, UpdateInfo, UpdateMeta, UpdateProgress};

/// The platform the fetched installers are for.
pub const PLATFORM_WINDOWS: &str = "windows-x86_64";
/// Installer artifacts are named `<INSTALLER_PREFIX><version>-x86_64.exe`.
pub const INSTALLER_PREFIX: &str = "VibeIDE-Setup-";
/// Successful runs looked at per check.
pub const RUN_LIMIT: usize = 5;
/// Builds kept on disk.
pub const KEEP: usize = 2;
/// `gh` calls other than the download are killed after this long.
const GH_TIMEOUT: Duration = Duration::from_secs(60);
/// The installer download is killed after this long.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// The first check runs this long after the daemon starts.
pub const FIRST_CHECK: Duration = Duration::from_secs(5);
/// Download progress is published at most this often.
const PROGRESS_EVERY: Duration = Duration::from_millis(250);
/// Release notes listed at most.
const MAX_NOTES: usize = 30;
/// Where `gh` usually lives when it isn't on the `PATH` the daemon has
/// (a daemon started over ssh gets a minimal one).
const GH_FALLBACKS: &[&str] = &[
    "/snap/bin/gh",
    "/usr/local/bin/gh",
    "/usr/bin/gh",
    "/opt/homebrew/bin/gh",
];

/// What to fetch, from where, how often.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdaterOptions {
    /// Poll at all; when off, the builds already on disk are still served.
    pub enabled: bool,
    /// `owner/name`.
    pub repo: String,
    pub branch: String,
    /// Workflow file name, e.g. `ci.yml`.
    pub workflow: String,
    pub interval: Duration,
    /// Wait this long after startup before the first check (a daemon
    /// started only for a moment never asks GitHub).
    pub first_check: Duration,
    /// The `gh` to run; `None`: found on the agent `PATH` (or a usual
    /// install location).
    pub gh: Option<PathBuf>,
    /// Where builds are kept: `<state>/updates`.
    pub dir: PathBuf,
    /// Builds kept on disk.
    pub keep: usize,
}

impl UpdaterOptions {
    /// From `config.toml`'s `[updates]`; builds go to `<state_dir>/updates`.
    pub fn from_config(c: &UpdatesConfig, state_dir: &Path) -> Self {
        Self {
            enabled: c.enabled,
            repo: c.repo.clone(),
            branch: c.branch.clone(),
            workflow: c.workflow.clone(),
            interval: Duration::from_secs(c.interval_mins.max(1) * 60),
            first_check: FIRST_CHECK,
            gh: c.gh.as_ref().map(PathBuf::from),
            dir: state_dir.join("updates"),
            keep: KEEP,
        }
    }
}

/// The daemon's update state, shared by every client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// The newest build on disk.
    pub latest: Option<UpdateMeta>,
    /// Why the last check failed.
    pub error: Option<String>,
    /// When the last check finished (unix seconds).
    pub checked_at: Option<u64>,
    pub progress: UpdateProgress,
}

/// A client's build, from its `CheckUpdate`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientBuild {
    pub platform: String,
    pub build: Option<u64>,
    pub commit: String,
}

/// See the module docs. Shared behind an `Arc`.
pub struct Updater {
    opts: UpdaterOptions,
    agent_path: Option<OsString>,
    status: watch::Sender<Status>,
    /// A check is running (checks never overlap).
    polling: AtomicBool,
    /// Release notes per (from commit, to commit).
    notes: Mutex<HashMap<(String, String), Vec<String>>>,
}

/// `VIBED_UPDATES=off` keeps `vibed serve` from polling GitHub.
pub const OFF_ENV: &str = "VIBED_UPDATES";

/// Why updates are off, for clients that ask anyway.
pub const OFF_TEXT: &str =
    "Update checks are off on this server ([updates] enabled = false in ~/.vibe/config.toml).";

impl Updater {
    /// Load the builds already in `opts.dir` (and remove unfinished
    /// downloads). `agent_path` is where `gh` is looked up.
    pub fn new(opts: UpdaterOptions, agent_path: Option<OsString>) -> Arc<Self> {
        let latest = load_cache(&opts.dir);
        let (status, _) = watch::channel(Status {
            latest,
            error: None,
            checked_at: None,
            progress: UpdateProgress::Idle,
        });
        Arc::new(Self {
            opts,
            agent_path,
            status,
            polling: AtomicBool::new(false),
            notes: Mutex::new(HashMap::new()),
        })
    }

    pub fn options(&self) -> &UpdaterOptions {
        &self.opts
    }

    /// Current state.
    pub fn status(&self) -> Status {
        self.status.borrow().clone()
    }

    /// Every state change, as it happens.
    pub fn subscribe(&self) -> watch::Receiver<Status> {
        self.status.subscribe()
    }

    fn set(&self, f: impl FnOnce(&mut Status)) {
        self.status.send_if_modified(|s| {
            let before = s.clone();
            f(s);
            *s != before
        });
    }

    /// Poll now, then every `interval` (when enabled). Must run inside a
    /// tokio runtime; abort the task to stop.
    pub fn spawn_loop(self: &Arc<Self>) -> Option<tokio::task::JoinHandle<()>> {
        if !self.opts.enabled {
            return None;
        }
        let me = Arc::clone(self);
        Some(tokio::spawn(async move {
            tokio::time::sleep(me.opts.first_check).await;
            loop {
                me.check_now();
                tokio::time::sleep(me.opts.interval).await;
            }
        }))
    }

    /// Start a check unless one is running (or updates are off). Returns
    /// at once; the result arrives on [`subscribe`](Self::subscribe). Must
    /// run inside a tokio runtime.
    pub fn check_now(self: &Arc<Self>) {
        if !self.opts.enabled {
            self.set(|s| s.error = Some(OFF_TEXT.into()));
            return;
        }
        if self.polling.swap(true, Ordering::SeqCst) {
            return; // already checking: that result is the answer
        }
        self.set(|s| s.progress = UpdateProgress::Checking);
        let me = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            me.check_blocking();
            me.polling.store(false, Ordering::SeqCst);
        });
    }

    /// One whole check (blocking): find the latest build, download it if
    /// it is new.
    pub fn check_blocking(&self) {
        self.set(|s| s.progress = UpdateProgress::Checking);
        let result = self.find_and_fetch();
        let now = unix_now();
        self.set(|s| {
            s.progress = UpdateProgress::Idle;
            s.checked_at = Some(now);
            match result {
                Ok(Some(meta)) => {
                    s.latest = Some(meta);
                    s.error = None;
                }
                Ok(None) => s.error = None,
                Err(e) => s.error = Some(e),
            }
        });
    }

    /// The newest build, downloaded if new; `None` when the one on disk is
    /// already the newest.
    fn find_and_fetch(&self) -> Result<Option<UpdateMeta>, String> {
        let gh = self.gh().ok_or_else(|| {
            "The GitHub CLI (gh) is not installed on the server, so it can't fetch updates."
                .to_string()
        })?;
        let runs = self.list_runs(&gh)?;
        if runs.is_empty() {
            return Err(format!(
                "No {} runs on {} yet.",
                self.opts.workflow, self.opts.branch
            ));
        }
        let mut found = None;
        for run in runs {
            let artifacts = self.list_artifacts(&gh, run.id)?;
            if let Some(a) = artifacts.into_iter().find(Artifact::is_installer) {
                found = Some((run, a));
                break;
            }
        }
        let Some((run, artifact)) = found else {
            return Err(format!(
                "None of the last {RUN_LIMIT} {} runs on {} has a Windows installer.",
                self.opts.workflow, self.opts.branch
            ));
        };
        let have = self.status.borrow().latest.clone();
        if let Some(have) = &have
            && have.build >= run.number
            && self
                .opts
                .dir
                .join(have.build.to_string())
                .join(&have.file_name)
                .is_file()
        {
            return Ok(None);
        }
        let meta = self.download(&gh, &run, &artifact)?;
        prune(&self.opts.dir, self.opts.keep);
        Ok(Some(meta))
    }

    /// `gh`: configured, on the agent `PATH`, or in a usual place.
    fn gh(&self) -> Option<PathBuf> {
        if let Some(g) = &self.opts.gh {
            return Some(g.clone());
        }
        let own = std::env::var_os("PATH").unwrap_or_default();
        let path = self.agent_path.as_deref().unwrap_or(&own);
        vibe_core::agent_env::find_in_path("gh", path)
            .or_else(|| GH_FALLBACKS.iter().map(PathBuf::from).find(|p| p.is_file()))
    }

    fn command(&self, gh: &Path) -> Command {
        let mut cmd = Command::new(gh);
        // Somewhere every gh (a snap one too) may read.
        let cwd = crate::platform::home_dir()
            .filter(|h| h.is_dir())
            .unwrap_or_else(|| PathBuf::from("/"));
        cmd.current_dir(cwd)
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .env("GH_SPINNER_DISABLED", "1")
            .env("NO_COLOR", "1")
            .env("GIT_TERMINAL_PROMPT", "0");
        if let Some(p) = &self.agent_path {
            cmd.env("PATH", p);
        }
        cmd
    }

    /// Run `gh args` (killed after [`GH_TIMEOUT`]); its stdout, or a
    /// readable error.
    fn gh_json(&self, gh: &Path, args: &[&str], what: &str) -> Result<Vec<u8>, String> {
        let mut cmd = self.command(gh);
        cmd.args(args);
        let out = vibe_git::output_with_timeout(cmd, GH_TIMEOUT)
            .map_err(|e| format!("Running gh ({}) failed: {e}", gh.display()))?;
        if out.status.success() {
            Ok(out.stdout)
        } else {
            Err(gh_error(what, &String::from_utf8_lossy(&out.stderr)))
        }
    }

    fn list_runs(&self, gh: &Path) -> Result<Vec<Run>, String> {
        let limit = RUN_LIMIT.to_string();
        let o = &self.opts;
        let json = self.gh_json(
            gh,
            &[
                "run",
                "list",
                "--repo",
                &o.repo,
                "--workflow",
                &o.workflow,
                "--branch",
                &o.branch,
                "--limit",
                &limit,
                "--json",
                "databaseId,number,headSha,createdAt,displayTitle",
            ],
            "Listing CI runs",
        )?;
        parse_runs(&json).map_err(|e| format!("Unexpected `gh run list` output: {e}"))
    }

    fn list_artifacts(&self, gh: &Path, run_id: u64) -> Result<Vec<Artifact>, String> {
        let path = format!("repos/{}/actions/runs/{run_id}/artifacts", self.opts.repo);
        let json = self.gh_json(gh, &["api", &path], "Listing the build's files")?;
        parse_artifacts(&json).map_err(|e| format!("Unexpected artifact list: {e}"))
    }

    /// Stream the installer into `<dir>/<build>.partial/`, check it and
    /// move it to `<dir>/<build>/`.
    fn download(&self, gh: &Path, run: &Run, a: &Artifact) -> Result<UpdateMeta, String> {
        let build = run.number;
        let fail = |e: String| format!("Downloading build {build} failed: {e}");
        let partial = self.opts.dir.join(format!("{build}.partial"));
        let _ = std::fs::remove_dir_all(&partial);
        std::fs::create_dir_all(&partial).map_err(|e| fail(e.to_string()))?;
        let result = self.stream_to(gh, run, a, &partial.join(&a.name));
        let (size, sha256) = match result {
            Ok(r) => r,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&partial);
                return Err(fail(e));
            }
        };
        let meta = UpdateMeta {
            build,
            commit: run.head_sha.clone(),
            version: version_of(&a.name).unwrap_or_default(),
            size,
            sha256,
            file_name: a.name.clone(),
            created_at: run.created_at.clone(),
            title: run.title.clone(),
        };
        let finish = || -> std::io::Result<()> {
            let json = serde_json::to_vec_pretty(&meta).map_err(std::io::Error::other)?;
            std::fs::write(partial.join(META_FILE), json)?;
            let done = self.opts.dir.join(build.to_string());
            let _ = std::fs::remove_dir_all(&done);
            std::fs::rename(&partial, &done)
        };
        finish().map_err(|e| {
            let _ = std::fs::remove_dir_all(&partial);
            fail(e.to_string())
        })?;
        Ok(meta)
    }

    /// `gh api .../artifacts/<id>/zip` into `dest`, publishing progress.
    /// Returns the size and sha256.
    fn stream_to(
        &self,
        gh: &Path,
        run: &Run,
        a: &Artifact,
        dest: &Path,
    ) -> Result<(u64, String), String> {
        let build = run.number;
        let total = a.size;
        self.set(|s| {
            s.progress = UpdateProgress::Fetching {
                build,
                done: 0,
                total,
            }
        });
        let mut cmd = self.command(gh);
        cmd.args([
            "api",
            &format!("repos/{}/actions/artifacts/{}/zip", self.opts.repo, a.id),
        ]);
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("running gh: {e}"))?;
        // Its process tree, killed with it (see `kill_group`).
        #[cfg(windows)]
        let job = vibe_launch::Job::new()
            .and_then(|j| j.assign(&child).map(|()| j))
            .ok();
        let mut stdout = child.stdout.take().expect("piped stdout");
        let mut stderr = child.stderr.take().expect("piped stderr");
        let errs = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr.read_to_end(&mut buf);
            buf
        });
        let mut file = std::fs::File::create(dest).map_err(|e| e.to_string())?;
        let mut hasher = Sha256::new();
        let mut head: Vec<u8> = Vec::with_capacity(2);
        let mut done = 0u64;
        let mut buf = vec![0u8; 256 * 1024];
        let mut published = Instant::now();
        let started = Instant::now();
        let copied: Result<(), String> = loop {
            if started.elapsed() > DOWNLOAD_TIMEOUT {
                break Err(format!(
                    "timed out after {} min",
                    DOWNLOAD_TIMEOUT.as_secs() / 60
                ));
            }
            let n = match stdout.read(&mut buf) {
                Ok(0) => break Ok(()),
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => break Err(e.to_string()),
            };
            if head.len() < 2 {
                head.extend(buf[..n].iter().take(2 - head.len()));
            }
            hasher.update(&buf[..n]);
            if let Err(e) = file.write_all(&buf[..n]) {
                break Err(e.to_string());
            }
            done += n as u64;
            if published.elapsed() >= PROGRESS_EVERY {
                published = Instant::now();
                self.set(|s| s.progress = UpdateProgress::Fetching { build, done, total });
            }
        };
        if copied.is_err() {
            kill_group(
                &mut child,
                #[cfg(windows)]
                job.as_ref(),
            );
        }
        let status = child.wait().map_err(|e| e.to_string())?;
        let stderr = String::from_utf8_lossy(&errs.join().unwrap_or_default()).into_owned();
        copied?;
        if !status.success() {
            return Err(gh_error("Downloading the installer", &stderr));
        }
        file.sync_all().map_err(|e| e.to_string())?;
        self.set(|s| s.progress = UpdateProgress::Fetching { build, done, total });
        if total > 0 && done != total {
            return Err(format!("got {done} of {total} bytes"));
        }
        if head != b"MZ"[..] {
            return Err(
                "the artifact is not a Windows executable (was it uploaded zipped?)".into(),
            );
        }
        let sha = hex(&hasher.finalize());
        if let Some(want) = &a.sha256
            && *want != sha
        {
            return Err(format!("sha256 mismatch: GitHub says {want}, got {sha}"));
        }
        Ok((done, sha))
    }

    /// The update state for `client`: is the latest build newer than
    /// theirs, and what changed (blocking: may ask GitHub for the notes).
    pub fn info_for(&self, client: &ClientBuild) -> UpdateInfo {
        let st = self.status();
        let available = st.latest.as_ref().is_some_and(|l| is_newer_for(l, client));
        let notes = match (&st.latest, available) {
            (Some(l), true) => self.notes_between(&client.commit, l),
            _ => Vec::new(),
        };
        UpdateInfo {
            available,
            latest: st.latest,
            notes,
            error: st.error,
            checked_at: st.checked_at,
            progress: st.progress,
        }
    }

    /// What changed from `from` to `to` (cached; blocking). Falls back to
    /// the build's run title when GitHub can't say.
    fn notes_between(&self, from: &str, to: &UpdateMeta) -> Vec<String> {
        let fallback = || {
            vec![to.title.clone()]
                .into_iter()
                .filter(|t| !t.is_empty())
                .collect()
        };
        if from.is_empty() || to.commit.is_empty() {
            return fallback();
        }
        let key = (from.to_string(), to.commit.clone());
        if let Some(n) = self.notes_cache().get(&key) {
            return n.clone();
        }
        let notes = self
            .gh()
            .ok_or_else(String::new)
            .and_then(|gh| {
                let path = format!("repos/{}/compare/{from}...{}", self.opts.repo, to.commit);
                self.gh_json(&gh, &["api", &path], "Comparing commits")
            })
            .and_then(|json| release_notes(&json))
            .unwrap_or_else(|e| {
                if !e.is_empty() {
                    eprintln!("vibed: release notes for {from}...{}: {e}", to.commit);
                }
                fallback()
            });
        let notes = if notes.is_empty() { fallback() } else { notes };
        self.notes_cache().insert(key, notes.clone());
        notes
    }

    fn notes_cache(&self) -> std::sync::MutexGuard<'_, HashMap<(String, String), Vec<String>>> {
        self.notes.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Up to [`UPDATE_CHUNK`] bytes of build `build`'s installer from
    /// `offset`, and its total size (blocking).
    pub fn chunk(&self, build: u64, offset: u64) -> Result<(Vec<u8>, u64), (ErrorCode, String)> {
        let not_found = || {
            (
                ErrorCode::NotFound,
                format!("build {build} is not on the server (any more); check for updates again"),
            )
        };
        let dir = self.opts.dir.join(build.to_string());
        let meta = read_meta(&dir).ok_or_else(not_found)?;
        let mut file = std::fs::File::open(dir.join(&meta.file_name)).map_err(|_| not_found())?;
        let io = |e: std::io::Error| (ErrorCode::Io, e.to_string());
        let total = file.metadata().map_err(io)?.len();
        if offset > total {
            return Err((
                ErrorCode::InvalidRequest,
                format!("offset {offset} is past the end ({total} bytes)"),
            ));
        }
        file.seek(SeekFrom::Start(offset)).map_err(io)?;
        let want = (total - offset).min(UPDATE_CHUNK as u64) as usize;
        let mut bytes = vec![0u8; want];
        file.read_exact(&mut bytes).map_err(io)?;
        Ok((bytes, total))
    }
}

/// `latest` is an update for `client`: same platform, higher build.
/// Local builds (no build number) are never offered one.
pub fn is_newer_for(latest: &UpdateMeta, client: &ClientBuild) -> bool {
    client.platform == PLATFORM_WINDOWS && client.build.is_some_and(|b| latest.build > b)
}

const META_FILE: &str = "meta.json";

fn read_meta(dir: &Path) -> Option<UpdateMeta> {
    let meta: UpdateMeta =
        serde_json::from_slice(&std::fs::read(dir.join(META_FILE)).ok()?).ok()?;
    safe_name(&meta.file_name).then_some(meta)
}

/// The newest complete build in `dir`; removes unfinished downloads.
fn load_cache(dir: &Path) -> Option<UpdateMeta> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut best: Option<UpdateMeta> = None;
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.ends_with(".partial") {
            let _ = std::fs::remove_dir_all(e.path());
            continue;
        }
        let Ok(build) = name.parse::<u64>() else {
            continue;
        };
        let Some(meta) = read_meta(&e.path()) else {
            continue;
        };
        let ok = meta.build == build
            && std::fs::metadata(e.path().join(&meta.file_name))
                .is_ok_and(|m| m.len() == meta.size);
        if ok && best.as_ref().is_none_or(|b| meta.build > b.build) {
            best = Some(meta);
        }
    }
    best
}

/// Keep the newest `keep` builds in `dir` (and no unfinished downloads).
pub fn prune(dir: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut builds = Vec::new();
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.ends_with(".partial") {
            let _ = std::fs::remove_dir_all(e.path());
        } else if let Ok(n) = name.parse::<u64>() {
            builds.push((n, e.path()));
        }
    }
    builds.sort_by_key(|b| std::cmp::Reverse(b.0));
    for (_, path) in builds.into_iter().skip(keep.max(1)) {
        let _ = std::fs::remove_dir_all(path);
    }
}

/// A file name we're willing to create: no paths, no dot-files.
fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

/// `0.1.0` from `VibeIDE-Setup-0.1.0-x86_64.exe`.
pub fn version_of(file_name: &str) -> Option<String> {
    let rest = file_name.strip_prefix(INSTALLER_PREFIX)?;
    let rest = rest.strip_suffix(".exe")?;
    let version = rest.strip_suffix("-x86_64").unwrap_or(rest);
    (!version.is_empty()).then(|| version.to_string())
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Kill `child` and what it started: its process group (unix) or its job
/// (Windows).
pub(crate) fn kill_group(
    child: &mut std::process::Child,
    #[cfg(windows)] job: Option<&vibe_launch::Job>,
) {
    #[cfg(unix)]
    if let Ok(pid) = libc::pid_t::try_from(child.id()) {
        // SAFETY: plain syscall on the process group we created.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
    #[cfg(windows)]
    if let Some(job) = job {
        job.terminate();
    }
    let _ = child.kill();
}

/// A user-facing error for a failed `gh` call: not logged in, offline, or
/// its own first line. A snap `gh`'s harmless "git: 'remote-https' is not
/// a git command" noise is skipped.
pub fn gh_error(what: &str, stderr: &str) -> String {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("gh auth login")
        || lower.contains("not logged in")
        || lower.contains("authentication required")
        || lower.contains("bad credentials")
        || lower.contains("http 401")
    {
        return "gh is not logged in on the server: run `gh auth login` there.".into();
    }
    let line = stderr
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.contains("remote-https") && !l.starts_with("git: '"))
        .unwrap_or("gh failed")
        .to_string();
    if [
        "could not resolve host",
        "no such host",
        "dial tcp",
        "connection refused",
        "network is unreachable",
        "i/o timeout",
        "tls handshake timeout",
    ]
    .iter()
    .any(|m| lower.contains(m))
    {
        return format!("GitHub is unreachable from the server (offline?): {line}");
    }
    format!("{what} failed: {line}")
}

/// One CI run (finished or not).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub id: u64,
    pub number: u64,
    pub head_sha: String,
    pub created_at: String,
    pub title: String,
}

/// `gh run list --json databaseId,number,headSha,createdAt,displayTitle`,
/// newest (highest number) first.
pub fn parse_runs(json: &[u8]) -> Result<Vec<Run>, String> {
    let v: serde_json::Value = serde_json::from_slice(json).map_err(|e| e.to_string())?;
    let list = v.as_array().ok_or("not a list")?;
    let text = |r: &serde_json::Value, k: &str| {
        r.get(k)
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string()
    };
    let mut runs = list
        .iter()
        .map(|r| {
            Ok(Run {
                id: r
                    .get("databaseId")
                    .and_then(|x| x.as_u64())
                    .ok_or("no databaseId")?,
                number: r
                    .get("number")
                    .and_then(|x| x.as_u64())
                    .ok_or("no number")?,
                head_sha: text(r, "headSha"),
                created_at: text(r, "createdAt"),
                title: text(r, "displayTitle"),
            })
        })
        .collect::<Result<Vec<_>, &str>>()?;
    runs.sort_by_key(|r| std::cmp::Reverse(r.number));
    Ok(runs)
}

/// One build artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Artifact {
    pub id: u64,
    pub name: String,
    pub size: u64,
    pub expired: bool,
    /// From the API's `digest` (`sha256:<hex>`), when it gives one.
    pub sha256: Option<String>,
}

impl Artifact {
    /// The unzipped Windows installer, still downloadable.
    pub fn is_installer(&self) -> bool {
        !self.expired
            && self.name.starts_with(INSTALLER_PREFIX)
            && self.name.ends_with(".exe")
            && safe_name(&self.name)
    }
}

/// `gh api repos/<repo>/actions/runs/<id>/artifacts`.
pub fn parse_artifacts(json: &[u8]) -> Result<Vec<Artifact>, String> {
    let v: serde_json::Value = serde_json::from_slice(json).map_err(|e| e.to_string())?;
    let list = v
        .get("artifacts")
        .and_then(|a| a.as_array())
        .ok_or("no `artifacts` list")?;
    Ok(list
        .iter()
        .filter_map(|a| {
            Some(Artifact {
                id: a.get("id")?.as_u64()?,
                name: a.get("name")?.as_str()?.to_string(),
                size: a.get("size_in_bytes").and_then(|s| s.as_u64()).unwrap_or(0),
                expired: a.get("expired").and_then(|e| e.as_bool()).unwrap_or(false),
                sha256: a
                    .get("digest")
                    .and_then(|d| d.as_str())
                    .and_then(|d| d.strip_prefix("sha256:"))
                    .map(|d| d.to_ascii_lowercase()),
            })
        })
        .collect())
}

/// Release notes from `gh api repos/<repo>/compare/<from>...<to>` (commits
/// oldest first), newest first: the titles of the merged pull requests
/// ("Merge pull request #N from …" commits, whose body's first line is
/// the PR title), or every commit's subject when nothing was merged
/// through a pull request.
pub fn release_notes(json: &[u8]) -> Result<Vec<String>, String> {
    let v: serde_json::Value = serde_json::from_slice(json).map_err(|e| e.to_string())?;
    let commits = v
        .get("commits")
        .and_then(|c| c.as_array())
        .ok_or("no `commits` list")?;
    let messages: Vec<&str> = commits
        .iter()
        .filter_map(|c| c.get("commit")?.get("message")?.as_str())
        .collect();
    let mut prs = Vec::new();
    let mut subjects = Vec::new();
    for m in messages.iter().rev() {
        let mut lines = m.lines();
        let subject = lines.next().unwrap_or_default().trim();
        if let Some(rest) = subject.strip_prefix("Merge pull request #") {
            let number: String = rest.chars().take_while(char::is_ascii_digit).collect();
            let title = lines.map(str::trim).find(|l| !l.is_empty());
            prs.push(match title {
                Some(t) if !number.is_empty() => format!("{t} (#{number})"),
                Some(t) => t.to_string(),
                None => subject.to_string(),
            });
        } else if !subject.is_empty() && !subject.starts_with("Merge branch ") {
            subjects.push(subject.to_string());
        }
    }
    let mut notes = if prs.is_empty() { subjects } else { prs };
    if notes.len() > MAX_NOTES {
        let more = notes.len() - (MAX_NOTES - 1);
        notes.truncate(MAX_NOTES - 1);
        notes.push(format!("…and {more} more"));
    }
    Ok(notes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_parse_newest_first() {
        let json = br#"[
          {"createdAt":"2026-12-21T11:07:02Z","databaseId":50786932120,"displayTitle":"Merge pull request #15 from x/y","headSha":"47db49c","number":49},
          {"createdAt":"2026-12-21T12:04:58Z","databaseId":50796620577,"displayTitle":"Merge pull request #16 from x/z","headSha":"d63bc25","number":55}
        ]"#;
        let runs = parse_runs(json).unwrap();
        assert_eq!(runs.iter().map(|r| r.number).collect::<Vec<_>>(), [55, 49]);
        assert_eq!(runs[0].id, 50796620577);
        assert_eq!(runs[0].head_sha, "d63bc25");
        assert_eq!(runs[0].title, "Merge pull request #16 from x/z");
        assert!(parse_runs(b"{}").is_err());
        assert!(parse_runs(br#"[{"number":1}]"#).is_err());
        assert_eq!(parse_runs(b"[]").unwrap(), vec![]);
    }

    #[test]
    fn artifacts_parse_and_the_installer_is_the_unzipped_exe() {
        let json = br#"{"total_count":4,"artifacts":[
          {"id":1,"name":"vibed-linux","size_in_bytes":10,"expired":false,"digest":"sha256:aa"},
          {"id":2,"name":"vibe-ide-windows-installer","size_in_bytes":20,"expired":false},
          {"id":3,"name":"VibeIDE-Setup-0.1.0-x86_64.exe","size_in_bytes":30,"expired":false,"digest":"sha256:ABCD"},
          {"id":4,"name":"VibeIDE-Setup-0.0.9-x86_64.exe","size_in_bytes":30,"expired":true}
        ]}"#;
        let a = parse_artifacts(json).unwrap();
        assert_eq!(a.len(), 4);
        let installers: Vec<_> = a.iter().filter(|a| a.is_installer()).collect();
        assert_eq!(installers.len(), 1);
        assert_eq!(installers[0].id, 3);
        assert_eq!(installers[0].sha256.as_deref(), Some("abcd"));
        assert_eq!(a[1].sha256, None);
        assert!(parse_artifacts(b"[]").is_err());
    }

    #[test]
    fn versions_come_from_the_installer_name() {
        assert_eq!(
            version_of("VibeIDE-Setup-0.1.0-x86_64.exe").as_deref(),
            Some("0.1.0")
        );
        assert_eq!(
            version_of("VibeIDE-Setup-1.2.3.exe").as_deref(),
            Some("1.2.3")
        );
        assert_eq!(version_of("other.exe"), None);
        assert_eq!(version_of("VibeIDE-Setup-.exe"), None);
    }

    #[test]
    fn names_are_checked_before_touching_the_disk() {
        assert!(safe_name("VibeIDE-Setup-0.1.0-x86_64.exe"));
        for bad in ["", ".hidden", "../x.exe", "a/b.exe", "a\\b.exe", "a b.exe"] {
            assert!(!safe_name(bad), "{bad:?}");
        }
    }

    fn compare(messages: &[&str]) -> Vec<u8> {
        let commits: Vec<_> = messages
            .iter()
            .map(|m| serde_json::json!({"sha": "x", "commit": {"message": m}}))
            .collect();
        serde_json::to_vec(&serde_json::json!({ "commits": commits })).unwrap()
    }

    #[test]
    fn notes_are_merged_pr_titles_newest_first() {
        let json = compare(&[
            "feat: a thing\n\nlong body",
            "Merge pull request #15 from me/fast\n\nCI: faster installers",
            "fix: typo",
            "Merge pull request #16 from me/voice\n\nVoice: live transcription\n\nmore",
            "Merge pull request #17 from me/bare",
        ]);
        assert_eq!(
            release_notes(&json).unwrap(),
            [
                "Merge pull request #17 from me/bare",
                "Voice: live transcription (#16)",
                "CI: faster installers (#15)",
            ]
        );
    }

    #[test]
    fn notes_fall_back_to_commit_subjects() {
        let json = compare(&[
            "first\n\nbody",
            "Merge branch 'master' into x",
            "second (#9)",
        ]);
        assert_eq!(release_notes(&json).unwrap(), ["second (#9)", "first"]);
        assert_eq!(release_notes(&compare(&[])).unwrap(), Vec::<String>::new());
        assert!(release_notes(b"{}").is_err());

        let many: Vec<String> = (0..40).map(|i| format!("c{i}")).collect();
        let refs: Vec<&str> = many.iter().map(String::as_str).collect();
        let notes = release_notes(&compare(&refs)).unwrap();
        assert_eq!(notes.len(), MAX_NOTES);
        assert_eq!(notes[0], "c39");
        assert_eq!(notes.last().unwrap(), "…and 11 more");
    }

    #[test]
    fn gh_errors_read_well() {
        assert_eq!(
            gh_error(
                "Listing CI runs",
                "To get started with GitHub CLI, please run:  gh auth login\n"
            ),
            "gh is not logged in on the server: run `gh auth login` there."
        );
        assert!(
            gh_error("x", "git: 'remote-https' is not a git command. See 'git --help'.\nerror connecting to api.github.com: dial tcp: lookup api.github.com: no such host")
                .starts_with("GitHub is unreachable from the server (offline?): error connecting")
        );
        assert_eq!(
            gh_error(
                "Listing CI runs",
                "git: 'remote-https' is not a git command.\nHTTP 404: Not Found\n"
            ),
            "Listing CI runs failed: HTTP 404: Not Found"
        );
        assert_eq!(gh_error("x", ""), "x failed: gh failed");
    }

    fn meta(build: u64) -> UpdateMeta {
        UpdateMeta {
            build,
            commit: "c".repeat(40),
            version: "0.1.0".into(),
            size: 4,
            sha256: String::new(),
            file_name: "VibeIDE-Setup-0.1.0-x86_64.exe".into(),
            created_at: String::new(),
            title: "t".into(),
        }
    }

    fn put(dir: &Path, m: &UpdateMeta) {
        let d = dir.join(m.build.to_string());
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(&m.file_name), b"MZ!!").unwrap();
        std::fs::write(d.join(META_FILE), serde_json::to_vec(m).unwrap()).unwrap();
    }

    #[test]
    fn cache_loads_the_newest_complete_build_and_prunes() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        put(dir, &meta(55));
        put(dir, &meta(49));
        put(dir, &meta(35));
        // Incomplete: wrong size.
        let mut bad = meta(60);
        bad.size = 99;
        put(dir, &bad);
        std::fs::create_dir_all(dir.join("61.partial")).unwrap();
        assert_eq!(load_cache(dir).map(|m| m.build), Some(55));
        assert!(!dir.join("61.partial").exists());

        prune(dir, 2);
        let mut left: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["55", "60"]);
        assert_eq!(load_cache(&tmp.path().join("missing")), None);
    }

    #[test]
    fn only_newer_windows_builds_are_offered() {
        let client = |platform: &str, build| ClientBuild {
            platform: platform.into(),
            build,
            commit: String::new(),
        };
        let m = meta(58);
        assert!(is_newer_for(&m, &client(PLATFORM_WINDOWS, Some(57))));
        assert!(!is_newer_for(&m, &client(PLATFORM_WINDOWS, Some(58))));
        assert!(!is_newer_for(&m, &client(PLATFORM_WINDOWS, Some(60))));
        assert!(!is_newer_for(&m, &client(PLATFORM_WINDOWS, None)));
        assert!(!is_newer_for(&m, &client("linux-x86_64", Some(1))));
    }

    #[test]
    fn chunks_read_from_the_cached_build() {
        let tmp = tempfile::tempdir().unwrap();
        let mut m = meta(58);
        let body: Vec<u8> = (0..(UPDATE_CHUNK + 10)).map(|i| (i % 251) as u8).collect();
        m.size = body.len() as u64;
        put(tmp.path(), &m);
        std::fs::write(tmp.path().join("58").join(&m.file_name), &body).unwrap();
        let u = Updater::new(
            UpdaterOptions {
                enabled: false,
                repo: "o/r".into(),
                branch: "master".into(),
                workflow: "ci.yml".into(),
                interval: Duration::from_secs(600),
                first_check: Duration::ZERO,
                gh: None,
                dir: tmp.path().into(),
                keep: KEEP,
            },
            None,
        );
        assert_eq!(u.status().latest.map(|l| l.build), Some(58));
        let (a, total) = u.chunk(58, 0).unwrap();
        assert_eq!((a.len(), total), (UPDATE_CHUNK, body.len() as u64));
        let (b, _) = u.chunk(58, UPDATE_CHUNK as u64).unwrap();
        assert_eq!(b, &body[UPDATE_CHUNK..]);
        let (end, _) = u.chunk(58, total).unwrap();
        assert!(end.is_empty());
        assert_eq!(
            u.chunk(58, total + 1).unwrap_err().0,
            ErrorCode::InvalidRequest
        );
        assert_eq!(u.chunk(57, 0).unwrap_err().0, ErrorCode::NotFound);
    }
}
