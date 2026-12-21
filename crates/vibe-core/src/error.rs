use std::path::PathBuf;

use vibe_git::GitError;

#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    #[error(
        "invalid project name {0:?}: use 1-100 of [A-Za-z0-9._-], not starting with '.' or '-'"
    )]
    InvalidName(String),
    #[error("already exists: {0}")]
    AlreadyExists(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("not a git repository: {}", .0.display())]
    NotAGitRepo(PathBuf),
    #[error("invalid path {}: {reason}", path.display())]
    InvalidPath { path: PathBuf, reason: String },
    #[error("config error: {0}")]
    Config(String),
    #[error("project registry error: {0}")]
    Registry(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Git(#[from] GitError),
}

pub type Result<T> = std::result::Result<T, CoreError>;
