//! Checking and repairing a project repo a crash damaged (protocol 62):
//! see [`ClientMsg::CheckRepo`](crate::ClientMsg::CheckRepo) and
//! [`ClientMsg::RepairRepo`](crate::ClientMsg::RepairRepo). A git error
//! that looks like such damage comes back as
//! [`ErrorCode::RepoDamaged`](crate::ErrorCode::RepoDamaged), so the
//! client can offer the repair instead of git's message alone.

use serde::{Deserialize, Serialize};

/// What part of the repo a [`RepoProblem`] is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RepoProblemKind {
    /// `.git/config`.
    Config,
    /// `HEAD` of the main checkout or of a worktree.
    Head,
    /// The index (staging area) of the main checkout or a worktree.
    Index,
    /// A branch or tag ref.
    Ref,
    /// `packed-refs`.
    PackedRefs,
    /// A link between the repo and a worktree (a session's included).
    Worktree,
    /// A stale `*.lock` file a git that died left behind.
    Lock,
    /// Missing or broken objects (`git fsck`); never fixed by the repair.
    Objects,
}

/// One thing wrong with a repo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoProblem {
    pub kind: RepoProblemKind,
    /// The damaged file, relative to the project folder when inside it
    /// (`.git/config`), else absolute.
    pub path: String,
    /// What is wrong, in words for the user ("is filled with zero bytes").
    pub reason: String,
    /// [`ClientMsg::RepairRepo`](crate::ClientMsg::RepairRepo) can fix it;
    /// otherwise `reason` says what to do.
    pub fixable: bool,
}

/// Reply to [`ClientMsg::CheckRepo`](crate::ClientMsg::CheckRepo).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoHealth {
    pub project_id: String,
    /// Empty when the repo is healthy.
    pub problems: Vec<RepoProblem>,
}

/// Reply to [`ClientMsg::RepairRepo`](crate::ClientMsg::RepairRepo).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoRepair {
    pub project_id: String,
    /// What the repair did, one line per step.
    pub log: Vec<String>,
    /// Where the damaged files were moved (`.git/vibe-repair-<time>`);
    /// `None` when none were replaced.
    pub backup_dir: Option<String>,
    /// Problems still there afterwards (empty: healthy again).
    pub remaining: Vec<RepoProblem>,
}
