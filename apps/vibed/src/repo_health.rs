//! `CheckRepo` / `RepairRepo`: a project repo a crash damaged, checked and
//! repaired with `vibe_git::health`, using the copy of its `.git/config`
//! the project layer keeps in the state dir.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use vibe_core::CoreError;
use vibe_git::health::{self, KnownWorktree, ProblemKind, RepairOptions};
use vibe_proto::{RepoHealth, RepoProblem, RepoProblemKind, RepoRepair};

use crate::server::State;

type Result<T> = std::result::Result<T, CoreError>;

/// Repos being repaired: one repair at a time each.
static REPAIRING: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

/// `ClientMsg::CheckRepo` (blocking).
pub(crate) fn check(state: &State, project_id: &str) -> Result<RepoHealth> {
    let path = state.projects.path_of(project_id)?;
    let problems = health::check_repo_with(&path, &session_worktrees(state, project_id))?;
    Ok(RepoHealth {
        project_id: project_id.to_string(),
        problems: problems.into_iter().map(wire).collect(),
    })
}

/// `ClientMsg::RepairRepo` (blocking).
pub(crate) fn repair(state: &State, project_id: &str) -> Result<RepoRepair> {
    let path = state.projects.path_of(project_id)?;
    let _guard = Repairing::begin(&path)?;
    let opts = RepairOptions {
        saved_config: state.projects.saved_git_config(project_id),
        origin_url: None,
        stamp: stamp(),
        worktrees: session_worktrees(state, project_id),
    };
    eprintln!(
        "vibed: repairing the repo of project {project_id} ({})",
        path.display()
    );
    let report = health::repair_repo(&path, &opts)?;
    for line in &report.log {
        eprintln!("vibed: repair {project_id}: {line}");
    }
    // A good config again: keep it.
    state.projects.snapshot_git_config(project_id, &path);
    Ok(RepoRepair {
        project_id: project_id.to_string(),
        log: report.log,
        backup_dir: report.backup_dir.map(|b| shown(&path, &b)),
        remaining: report.remaining.into_iter().map(wire).collect(),
    })
}

/// The project's sessions' worktrees and branches, so their links get
/// checked and relinked too.
fn session_worktrees(state: &State, project_id: &str) -> Vec<KnownWorktree> {
    state
        .sessions
        .list(Some(project_id))
        .into_iter()
        .map(|s| KnownWorktree {
            path: s.worktree_path.into(),
            branch: Some(s.branch).filter(|b| !b.is_empty()),
        })
        .collect()
}

/// Now in America/Chicago, for the backup folder's name.
fn stamp() -> String {
    jiff::ZonedDateTime::now()
        .in_tz("America/Chicago")
        .map(|z| z.strftime("%Y%m%d-%H%M%S").to_string())
        .unwrap_or_else(|_| {
            let secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or_default();
            secs.to_string()
        })
}

/// `p` relative to the project folder when inside it.
fn shown(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .map(|r| r.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| p.to_string_lossy().into_owned())
}

fn wire(p: health::RepoProblem) -> RepoProblem {
    RepoProblem {
        kind: match p.kind {
            ProblemKind::Config => RepoProblemKind::Config,
            ProblemKind::Head => RepoProblemKind::Head,
            ProblemKind::Index => RepoProblemKind::Index,
            ProblemKind::Ref => RepoProblemKind::Ref,
            ProblemKind::PackedRefs => RepoProblemKind::PackedRefs,
            ProblemKind::Worktree => RepoProblemKind::Worktree,
            ProblemKind::Lock => RepoProblemKind::Lock,
            ProblemKind::Objects => RepoProblemKind::Objects,
        },
        path: p.path,
        reason: p.reason,
        fixable: p.fixable,
    }
}

/// Marks a repo (by its folder) as being repaired until dropped.
struct Repairing(PathBuf);

impl Repairing {
    fn begin(repo: &Path) -> Result<Self> {
        let mut set = REPAIRING.lock().unwrap_or_else(|e| e.into_inner());
        if !set.insert(repo.to_path_buf()) {
            return Err(CoreError::Busy(
                "this project's repo is already being repaired".into(),
            ));
        }
        Ok(Self(repo.to_path_buf()))
    }
}

impl Drop for Repairing {
    fn drop(&mut self) {
        REPAIRING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}
