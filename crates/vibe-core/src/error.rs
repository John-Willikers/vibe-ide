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
    #[error("session not found: {0}")]
    SessionNotFound(String),
    #[error("session {0} already has a running agent")]
    AlreadyRunning(String),
    #[error("session {0} has no running agent")]
    NotRunning(String),
    /// The agent can't take the request now (e.g. not reading its input).
    #[error("{0}")]
    Busy(String),
    /// The request doesn't fit the session's current view.
    #[error("{0}")]
    WrongView(String),
    /// A malformed or unsupported request (e.g. a chat message Claude
    /// can't take).
    #[error("{0}")]
    Invalid(String),
    #[error("unknown agent {0:?}")]
    UnknownAgent(String),
    #[error("agent command `{command}` not found on PATH (searched: {searched})")]
    AgentNotFound { command: String, searched: String },
    #[error("pty error: {0}")]
    Pty(String),
    #[error("session state error: {0}")]
    SessionState(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Git(#[from] GitError),
}

pub type Result<T> = std::result::Result<T, CoreError>;

impl From<vibe_config::ConfigError> for CoreError {
    fn from(e: vibe_config::ConfigError) -> Self {
        match e {
            vibe_config::ConfigError::Io(e) => CoreError::Io(e),
            vibe_config::ConfigError::Invalid(m) | vibe_config::ConfigError::Unsupported(m) => {
                CoreError::Config(m)
            }
        }
    }
}
