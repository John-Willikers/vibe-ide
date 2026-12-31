//! Projects on a host: every non-hidden folder in the projects root, plus
//! "external" folders registered from elsewhere on disk.
//!
//! Persistent state lives in `<state_dir>/projects.json`:
//!
//! ```json
//! { "external": [{ "id": "ext-foo", "path": "/home/me/foo" }],
//!   "last_opened": { "my-app": 1766300000 },
//!   "default_agents": { "my-app": "gemini" },
//!   "share_transcripts": ["my-app"],
//!   "relocated": ["my-game"],
//!   "old_copies": { "my-game": ["/home/me/vibed/my-game"] } }
//! ```
//!
//! A project of the root moved elsewhere ([`ProjectManager::relocate`])
//! becomes an external entry under its old id, listed in `relocated`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use vibe_git::GitBackend;
use vibe_proto::ProjectInfo;

use crate::config::Config;
use crate::error::{CoreError, Result};
use crate::fsutil::{self, write_atomic};

const REGISTRY_FILE: &str = "projects.json";
const EXTERNAL_PREFIX: &str = "ext-";
const MAX_NAME_LEN: usize = 100;
/// `<state_dir>/git-config/<id>.config`: known-good `.git/config` copies.
const CONFIG_SNAPSHOT_DIR: &str = "git-config";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Registry {
    #[serde(default)]
    external: Vec<ExternalEntry>,
    /// Project id -> unix seconds. Entries for projects that no longer exist
    /// are kept (harmless, and they come back if the folder does).
    #[serde(default)]
    last_opened: BTreeMap<String, i64>,
    /// Project id -> agent its new sessions use by default.
    #[serde(default)]
    default_agents: BTreeMap<String, String>,
    /// Projects that share their sessions' Claude transcripts on PR
    /// pushes (off unless listed).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    share_transcripts: BTreeSet<String>,
    /// Ids of projects of the projects root that were moved out of it
    /// ([`ProjectManager::relocate`]): they are external entries now, and
    /// a folder of that name in the root (the old copy) is no project.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    relocated: BTreeSet<String>,
    /// Project id -> the folders its moves left behind, oldest first, each
    /// until [`ProjectManager::forget_old_copy`] (after it is deleted).
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "old_copies_compat"
    )]
    old_copies: BTreeMap<String, Vec<PathBuf>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ExternalEntry {
    id: String,
    path: PathBuf,
}

/// Where a project id points.
struct Resolved {
    id: String,
    name: String,
    path: PathBuf,
    external: bool,
}

/// Lists, creates, registers and opens projects. Shareable behind `Arc`;
/// every method is blocking.
pub struct ProjectManager {
    config: Config,
    /// Canonical projects root, for comparing against canonicalized paths.
    root: PathBuf,
    git: Arc<dyn GitBackend>,
    registry: Mutex<Registry>,
    /// Projects being moved ([`crate::project_move`]) and sessions being
    /// started, under one lock so neither starts while the other runs.
    moving: Mutex<MoveState>,
}

#[derive(Default)]
struct MoveState {
    /// Ids of projects being moved: no new sessions meanwhile.
    moving: BTreeSet<String>,
    /// Sessions being started, per project id: no move meanwhile.
    starting: BTreeMap<String, usize>,
}

impl ProjectManager {
    /// Ensures the configured directories exist and loads the registry.
    /// A corrupted `projects.json` is an error; it is never overwritten.
    pub fn new(config: Config, git: Arc<dyn GitBackend>) -> Result<Self> {
        config.ensure_dirs()?;
        let root = fsutil::canonicalize(&config.projects_root)?;
        let registry = load_registry(&config.state_dir.join(REGISTRY_FILE))?;
        Ok(Self {
            config,
            root,
            git,
            registry: Mutex::new(registry),
            moving: Mutex::default(),
        })
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// All projects, most recently opened first, then by name.
    /// `active_sessions` is always 0 here; the session layer fills it in.
    pub fn list(&self) -> Result<Vec<ProjectInfo>> {
        let reg = self.lock().clone();
        let mut out = Vec::new();

        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue; // ids are strings; skip non-UTF-8 names
            };
            if !is_listable_name(&name) || reg.relocated.contains(&name) || !entry.path().is_dir() {
                continue;
            }
            out.push(Resolved {
                id: name.clone(),
                name,
                path: self.root.join(entry.file_name()),
                external: false,
            });
        }
        for ext in &reg.external {
            // An internal folder with the same id wins; don't list it twice.
            let shadowed = out.iter().any(|r| r.id == ext.id);
            if !shadowed && ext.path.is_dir() {
                out.push(external_resolved(ext));
            }
        }

        let mut infos: Vec<_> = out
            .into_iter()
            .map(|r| {
                let last = reg.last_opened.get(&r.id).copied();
                let agent = reg.default_agents.get(&r.id).cloned();
                let share = reg.share_transcripts.contains(&r.id);
                self.info(r, last, agent, share)
            })
            .collect();
        infos.sort_by(|a, b| {
            b.last_opened
                .cmp(&a.last_opened)
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(infos)
    }

    /// `mkdir <root>/<name>` + `git init -b master` + empty initial commit,
    /// then mark it opened.
    pub fn create(&self, name: &str) -> Result<ProjectInfo> {
        let path = self.new_project_path(name)?;
        // create_dir (not _all) is the atomic existence check.
        match fs::create_dir(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(CoreError::AlreadyExists(name.to_string()));
            }
            Err(e) => return Err(e.into()),
        }
        if let Err(e) = self.git.init_repo(&path) {
            // We just created this directory, so removing it is safe.
            let _ = fs::remove_dir_all(&path);
            return Err(e.into());
        }
        self.touch(name)
    }

    /// Where a new project `name` goes: `<root>/<name>`, once the checks
    /// [`create`](Self::create) makes pass (a valid name, no external
    /// project with that id, nothing at that path yet). Creates nothing.
    pub fn new_project_path(&self, name: &str) -> Result<PathBuf> {
        validate_name(name)?;
        if self.lock().external.iter().any(|e| e.id == name) {
            return Err(CoreError::AlreadyExists(name.to_string()));
        }
        let path = self.root.join(name);
        if fs::symlink_metadata(&path).is_ok() {
            return Err(CoreError::AlreadyExists(name.to_string()));
        }
        Ok(path)
    }

    /// Register a repo just cloned into `<root>/<name>` (at
    /// [`new_project_path`](Self::new_project_path)) and mark it opened,
    /// as [`create`](Self::create) does for a new one.
    pub fn register_cloned(&self, name: &str) -> Result<ProjectInfo> {
        validate_name(name)?;
        let path = self.root.join(name);
        if !path.is_dir() {
            return Err(CoreError::NotFound(name.to_string()));
        }
        if !self.git.is_repo(&path) {
            return Err(CoreError::NotAGitRepo(path));
        }
        self.touch(name)
    }

    /// Register a git repo that lives outside the projects root, without
    /// moving it. Paths inside the root resolve to that internal project.
    pub fn add_existing(&self, path: &Path) -> Result<ProjectInfo> {
        let canon = fsutil::canonicalize(path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => CoreError::NotFound(path.display().to_string()),
            _ => e.into(),
        })?;
        if !canon.is_dir() {
            return Err(invalid_path(&canon, "not a directory"));
        }

        if let Ok(rel) = canon.strip_prefix(&self.root) {
            let Some(Component::Normal(first)) = rel.components().next() else {
                return Err(invalid_path(&canon, "this is the projects root itself"));
            };
            let first = first.to_string_lossy();
            if first.starts_with('.') {
                return Err(invalid_path(
                    &canon,
                    "hidden folders in the projects root are not projects",
                ));
            }
            return self.get(&first);
        }

        // Bind the id first so the registry guard is dropped before `get`
        // locks it again.
        let registered = self.registered_id(&canon);
        if let Some(id) = registered {
            return self.get(&id);
        }
        if !self.git.is_repo(&canon) {
            return Err(CoreError::NotAGitRepo(canon));
        }

        let (resolved, last) = {
            let mut reg = self.lock();
            // Re-check under the lock: another caller may have raced us here.
            if let Some(existing) = reg.external.iter().find(|e| e.path == canon) {
                let last = reg.last_opened.get(&existing.id).copied();
                (external_resolved(existing), last)
            } else {
                let id = self.unique_external_id(&reg, &canon);
                let mut next = reg.clone();
                next.external.push(ExternalEntry {
                    id: id.clone(),
                    path: canon.clone(),
                });
                self.persist(&next)?;
                *reg = next;
                let r = Resolved {
                    id,
                    name: display_name(&canon),
                    path: canon,
                    external: true,
                };
                (r, None)
            }
        };
        // Git runs outside the lock.
        Ok(self.info(resolved, last, None, false))
    }

    pub fn get(&self, id: &str) -> Result<ProjectInfo> {
        let reg = self.lock().clone();
        let r = self.resolve(id, &reg)?;
        let last = reg.last_opened.get(&r.id).copied();
        let agent = reg.default_agents.get(&r.id).cloned();
        let share = reg.share_transcripts.contains(&r.id);
        Ok(self.info(r, last, agent, share))
    }

    /// The agent the project's new sessions use when they name none.
    pub fn default_agent(&self, id: &str) -> Option<String> {
        self.lock().default_agents.get(id).cloned()
    }

    /// Set (or with `None` clear) the project's default agent (persisted).
    /// The caller checks that the agent exists.
    pub fn set_default_agent(&self, id: &str, agent: Option<&str>) -> Result<ProjectInfo> {
        {
            let mut reg = self.lock();
            self.resolve(id, &reg)?;
            let mut next = reg.clone();
            match agent {
                Some(a) => next.default_agents.insert(id.to_string(), a.to_string()),
                None => next.default_agents.remove(id),
            };
            self.persist(&next)?;
            *reg = next;
        }
        self.get(id)
    }

    /// Whether the project shares its sessions' Claude transcripts with the
    /// team on PR pushes (off by default).
    pub fn share_transcripts(&self, id: &str) -> bool {
        self.lock().share_transcripts.contains(id)
    }

    /// Turn transcript sharing on or off for the project (persisted).
    pub fn set_share_transcripts(&self, id: &str, share: bool) -> Result<ProjectInfo> {
        {
            let mut reg = self.lock();
            self.resolve(id, &reg)?;
            let mut next = reg.clone();
            if share {
                next.share_transcripts.insert(id.to_string());
            } else {
                next.share_transcripts.remove(id);
            }
            self.persist(&next)?;
            *reg = next;
        }
        self.get(id)
    }

    /// [`get`](Self::get) and record that the project was opened now.
    pub fn open(&self, id: &str) -> Result<ProjectInfo> {
        let snapshot = self.lock().clone();
        self.resolve(id, &snapshot)?;
        self.touch(id)
    }

    pub fn path_of(&self, id: &str) -> Result<PathBuf> {
        let snapshot = self.lock().clone();
        Ok(self.resolve(id, &snapshot)?.path)
    }

    /// The copy of project `id`'s `.git/config` saved while it was good
    /// (see [`Self::snapshot_git_config`]), for repairing a damaged one.
    pub fn saved_git_config(&self, id: &str) -> Option<Vec<u8>> {
        fs::read(self.config_snapshot_path(id)).ok()
    }

    /// Keep a copy of the repo's `.git/config` in the state dir (on the
    /// system drive, away from the project's) when it reads fine and
    /// differs from the copy kept so far. A damaged config never replaces
    /// a good copy. Best effort: this is a safety net.
    pub fn snapshot_git_config(&self, id: &str, repo: &Path) {
        let Some(file) = vibe_git::health::config_file(repo) else {
            return;
        };
        let Ok(bytes) = fs::read(&file) else {
            return;
        };
        let dest = self.config_snapshot_path(id);
        if fs::read(&dest).is_ok_and(|old| old == bytes) {
            return;
        }
        if !vibe_git::health::config_is_sound(&bytes) {
            return;
        }
        let _ = dest
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| write_atomic(&dest, &bytes));
    }

    fn config_snapshot_path(&self, id: &str) -> PathBuf {
        self.config
            .state_dir
            .join(CONFIG_SNAPSHOT_DIR)
            .join(format!("{}.config", sanitize(id)))
    }

    /// Before the projects root changes: register every project folder in
    /// the current root as an external project under its own id
    /// (persisted), so it is still listed, with its settings, from the new
    /// root. Returns the ids registered now. Harmless while the root stays:
    /// an internal folder shadows an external entry with its id.
    pub fn keep_root_projects(&self) -> Result<Vec<String>> {
        let mut found = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if is_listable_name(&name) && entry.path().is_dir() {
                found.push((name, self.root.join(entry.file_name())));
            }
        }
        found.sort();
        let mut reg = self.lock();
        let mut next = reg.clone();
        let mut kept = Vec::new();
        for (id, path) in found {
            if next.external.iter().any(|e| e.id == id || e.path == path) {
                continue;
            }
            next.external.push(ExternalEntry {
                id: id.clone(),
                path,
            });
            kept.push(id);
        }
        if !kept.is_empty() {
            self.persist(&next)?;
            *reg = next;
        }
        Ok(kept)
    }

    /// The projects root, canonicalized.
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn git(&self) -> &Arc<dyn GitBackend> {
        &self.git
    }

    /// Point project `id` at `new_path` (a copy of its folder made outside
    /// the projects root, see [`crate::project_move`]), keeping its id and
    /// so its history and settings. A project of the root becomes an
    /// external entry under the same id, and the root folder of that name
    /// stops being a project. The old folder is remembered as the
    /// project's [`old_copy`](Self::old_copy). Persisted.
    pub fn relocate(&self, id: &str, new_path: &Path) -> Result<ProjectInfo> {
        if !new_path.is_dir() {
            return Err(CoreError::NotFound(new_path.display().to_string()));
        }
        if new_path.starts_with(&self.root) {
            return Err(invalid_path(new_path, "this is inside the projects root"));
        }
        {
            let mut reg = self.lock();
            let old = self.resolve(id, &reg)?;
            if reg
                .external
                .iter()
                .any(|e| e.id != id && e.path == new_path)
            {
                return Err(CoreError::AlreadyExists(new_path.display().to_string()));
            }
            let mut next = reg.clone();
            match next.external.iter_mut().find(|e| e.id == id) {
                Some(e) => e.path = new_path.to_path_buf(),
                None => next.external.push(ExternalEntry {
                    id: id.to_string(),
                    path: new_path.to_path_buf(),
                }),
            }
            if !old.external {
                next.relocated.insert(id.to_string());
            }
            let copies = next.old_copies.entry(id.to_string()).or_default();
            if !copies.contains(&old.path) {
                copies.push(old.path);
            }
            self.persist(&next)?;
            *reg = next;
        }
        self.get(id)
    }

    /// The folder project `id`'s last [`relocate`](Self::relocate) left
    /// behind, if it is still recorded.
    pub fn old_copy(&self, id: &str) -> Option<PathBuf> {
        self.old_copies(id).pop()
    }

    /// Every folder project `id`'s moves left behind that is still
    /// recorded, oldest first.
    pub fn old_copies(&self, id: &str) -> Vec<PathBuf> {
        self.lock().old_copies.get(id).cloned().unwrap_or_default()
    }

    /// Stop recording `old` as an old copy of project `id` (it was deleted,
    /// or isn't one any more). Persisted.
    pub fn forget_old_copy(&self, id: &str, old: &Path) -> Result<()> {
        let mut reg = self.lock();
        if !reg
            .old_copies
            .get(id)
            .is_some_and(|c| c.iter().any(|p| p == old))
        {
            return Ok(());
        }
        let mut next = reg.clone();
        if let Some(copies) = next.old_copies.get_mut(id) {
            copies.retain(|p| p != old);
            if copies.is_empty() {
                next.old_copies.remove(id);
            }
        }
        self.persist(&next)?;
        *reg = next;
        Ok(())
    }

    /// Mark project `id` as being moved until the guard drops: a second
    /// move is `Busy`, and so is [`check_not_moving`](Self::check_not_moving).
    /// Also `Busy` while a session of it is starting
    /// ([`begin_session_start`](Self::begin_session_start)).
    pub fn begin_move(&self, id: &str) -> Result<MoveGuard<'_>> {
        let mut state = self.move_state();
        if state.starting.get(id).is_some_and(|n| *n > 0) {
            return Err(CoreError::Busy(format!(
                "a session of project {id} is starting: try again in a moment"
            )));
        }
        if !state.moving.insert(id.to_string()) {
            return Err(CoreError::Busy(format!(
                "project {id} is already being moved"
            )));
        }
        Ok(MoveGuard {
            projects: self,
            id: id.to_string(),
        })
    }

    /// `Busy` while project `id` is being moved (new sessions wait).
    pub fn check_not_moving(&self, id: &str) -> Result<()> {
        if self.move_state().moving.contains(id) {
            return Err(moving_busy(id));
        }
        Ok(())
    }

    /// Mark a session of project `id` as starting until the guard drops (the
    /// session is in the session map by then): `Busy` while the project is
    /// being moved, and [`begin_move`](Self::begin_move) is `Busy` meanwhile.
    pub fn begin_session_start(&self, id: &str) -> Result<StartGuard<'_>> {
        let mut state = self.move_state();
        if state.moving.contains(id) {
            return Err(moving_busy(id));
        }
        *state.starting.entry(id.to_string()).or_default() += 1;
        Ok(StartGuard {
            projects: self,
            id: id.to_string(),
        })
    }

    fn move_state(&self) -> MutexGuard<'_, MoveState> {
        self.moving.lock().unwrap_or_else(|e| e.into_inner())
    }

    // ------------------------------------------------------------ internals

    fn lock(&self) -> MutexGuard<'_, Registry> {
        // The registry is only ever replaced wholesale after a successful
        // persist, so a panic elsewhere can't leave it half-updated.
        self.registry.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn registered_id(&self, canon: &Path) -> Option<String> {
        self.lock()
            .external
            .iter()
            .find(|e| e.path == canon)
            .map(|e| e.id.clone())
    }

    fn resolve(&self, id: &str, reg: &Registry) -> Result<Resolved> {
        if is_listable_name(id) && !reg.relocated.contains(id) {
            let path = self.root.join(id);
            if path.is_dir() {
                return Ok(Resolved {
                    id: id.to_string(),
                    name: id.to_string(),
                    path,
                    external: false,
                });
            }
        }
        reg.external
            .iter()
            .find(|e| e.id == id && e.path.is_dir())
            .map(external_resolved)
            .ok_or_else(|| CoreError::NotFound(id.to_string()))
    }

    /// Runs git; never call with the registry lock held.
    fn info(
        &self,
        r: Resolved,
        last_opened: Option<i64>,
        default_agent: Option<String>,
        share_transcripts: bool,
    ) -> ProjectInfo {
        // Non-repos and broken repos still show up, just without a branch.
        let branch = self.git.current_branch(&r.path).ok().flatten();
        // Whenever a project is listed, added or opened.
        self.snapshot_git_config(&r.id, &r.path);
        ProjectInfo {
            last_opened,
            id: r.id,
            name: r.name,
            path: r.path.to_string_lossy().into_owned(),
            branch,
            active_sessions: 0,
            external: r.external,
            default_agent,
            share_transcripts,
            // Probed in the background by vibed (it fills this in).
            storage: None,
        }
    }

    /// Set `last_opened[id] = now`, persist, and return the project.
    fn touch(&self, id: &str) -> Result<ProjectInfo> {
        let ts = now();
        let snapshot = {
            let mut reg = self.lock();
            let mut next = reg.clone();
            next.last_opened.insert(id.to_string(), ts);
            self.persist(&next)?;
            *reg = next;
            reg.clone()
        };
        let r = self.resolve(id, &snapshot)?;
        let agent = snapshot.default_agents.get(id).cloned();
        let share = snapshot.share_transcripts.contains(id);
        Ok(self.info(r, Some(ts), agent, share))
    }

    /// `ext-<basename>`, then `-2`, `-3`, ... until it clashes with neither a
    /// registered external id nor a folder in the projects root.
    fn unique_external_id(&self, reg: &Registry, path: &Path) -> String {
        let base = format!("{EXTERNAL_PREFIX}{}", sanitize(&display_name(path)));
        let taken =
            |id: &str| reg.external.iter().any(|e| e.id == id) || self.root.join(id).exists();
        if !taken(&base) {
            return base;
        }
        (2..)
            .map(|n| format!("{base}-{n}"))
            .find(|id| !taken(id))
            .expect("unbounded suffix search")
    }

    /// Atomically replace `projects.json` (see [`write_atomic`]).
    fn persist(&self, reg: &Registry) -> Result<()> {
        let json = serde_json::to_vec_pretty(reg)
            .map_err(|e| CoreError::Registry(format!("serialize: {e}")))?;
        write_atomic(&self.config.state_dir.join(REGISTRY_FILE), &json)?;
        Ok(())
    }
}

/// [`ProjectManager::begin_move`]'s mark; dropping it ends the move.
pub struct MoveGuard<'a> {
    projects: &'a ProjectManager,
    id: String,
}

impl Drop for MoveGuard<'_> {
    fn drop(&mut self) {
        self.projects.move_state().moving.remove(&self.id);
    }
}

/// [`ProjectManager::begin_session_start`]'s mark; dropping it ends the start.
pub struct StartGuard<'a> {
    projects: &'a ProjectManager,
    id: String,
}

impl Drop for StartGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.projects.move_state();
        if let Some(n) = state.starting.get_mut(&self.id) {
            *n -= 1;
            if *n == 0 {
                state.starting.remove(&self.id);
            }
        }
    }
}

fn moving_busy(id: &str) -> CoreError {
    CoreError::Busy(format!(
        "project {id} is being moved: start sessions once it's done"
    ))
}

/// `old_copies` values: a list, or one path (how protocol 60's first
/// builds wrote it).
fn old_copies_compat<'de, D>(d: D) -> std::result::Result<BTreeMap<String, Vec<PathBuf>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(PathBuf),
        Many(Vec<PathBuf>),
    }
    let raw = BTreeMap::<String, OneOrMany>::deserialize(d)?;
    Ok(raw
        .into_iter()
        .map(|(id, v)| match v {
            OneOrMany::One(p) => (id, vec![p]),
            OneOrMany::Many(ps) => (id, ps),
        })
        .collect())
}

fn load_registry(path: &Path) -> Result<Registry> {
    match fs::read_to_string(path) {
        Ok(text) => {
            let mut reg: Registry = serde_json::from_str(&text)
                .map_err(|e| CoreError::Registry(format!("{}: {e}", path.display())))?;
            // Registered before `fsutil::canonicalize` dropped `\\?\`.
            for e in &mut reg.external {
                e.path = fsutil::plain(std::mem::take(&mut e.path));
            }
            Ok(reg)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Registry::default()),
        Err(e) => Err(e.into()),
    }
}

fn external_resolved(e: &ExternalEntry) -> Resolved {
    Resolved {
        id: e.id.clone(),
        name: display_name(&e.path),
        path: e.path.clone(),
        external: true,
    }
}

/// Rules for names of new projects. The `ext-` prefix is reserved for
/// external project ids.
fn validate_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && !name.starts_with(EXTERNAL_PREFIX)
        && name.len() <= MAX_NAME_LEN
        && !name.starts_with('.')
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if ok {
        Ok(())
    } else {
        Err(CoreError::InvalidName(name.to_string()))
    }
}

/// Looser rule for folders already in the root (the user may have made them
/// by hand): any single non-hidden path component.
fn is_listable_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('.') && !name.contains(['/', '\\', '\0'])
}

fn display_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

/// Map anything outside `[A-Za-z0-9._-]` to `-` for use in an id.
fn sanitize(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    if s.is_empty() { "project".into() } else { s }
}

fn invalid_path(path: &Path, reason: &str) -> CoreError {
    CoreError::InvalidPath {
        path: path.to_path_buf(),
        reason: reason.to_string(),
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_replaces_odd_chars() {
        assert_eq!(sanitize("my proj!"), "my-proj-");
        assert_eq!(sanitize("ok.v2_x-y"), "ok.v2_x-y");
        assert_eq!(sanitize(""), "project");
    }

    #[test]
    fn listable_names() {
        assert!(is_listable_name("has space"));
        assert!(!is_listable_name(".worktrees"));
        assert!(!is_listable_name(".."));
        assert!(!is_listable_name("a/b"));
        assert!(!is_listable_name(""));
    }
}
