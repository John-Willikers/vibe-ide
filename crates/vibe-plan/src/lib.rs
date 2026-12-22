//! The issue planner's state on disk, shared by `vibed` and the planner
//! tool server (`vibed plan-mcp`, a separate process started by Claude):
//!
//! ```text
//! <state>/plans/<project_id>/inbox.json                    idea inbox
//! <state>/plans/<project_id>/inbox/<idea_id>/<name>        an idea's attachments
//! <state>/plans/<project_id>/issues.json                   Issues view cache
//! <state>/plans/<project_id>/threads/<thread_id>/plan.json drafts + spikes
//! <state>/plans/<project_id>/threads/<thread_id>/spikes/<spike_id>/  kept files
//! ```
//!
//! A thread id is its Plan session's id. Every read-modify-write holds an
//! exclusive `flock` on the folder's `.lock` file, so the daemon and the
//! tool server never lose each other's changes; files are replaced
//! atomically (write to a temp file, rename).
//!
//! The draft rules (ids, "dirty" after a publish, reparenting) live on
//! [`PlanFile`] so both writers apply them the same way.

pub mod body;
pub mod checklist;
pub mod publish;
pub mod store;

pub use store::{PlanFile, PlanStore, ThreadStore, blank_draft, now};

/// Errors from the plan store.
#[derive(Debug, thiserror::Error)]
pub enum PlanError {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{path}: {message}")]
    Corrupt { path: String, message: String },
    #[error("no draft {0}")]
    NoDraft(String),
    #[error("no spike {0}")]
    NoSpike(String),
    #[error("no idea {0}")]
    NoIdea(String),
    #[error("no attachment {0}")]
    NoAttachment(String),
    #[error("{0}")]
    Invalid(String),
}

pub type Result<T> = std::result::Result<T, PlanError>;
