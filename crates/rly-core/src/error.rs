use std::path::PathBuf;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum RlyError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("TOML parse error: {0}")]
    TomlDe(#[from] toml::de::Error),

    #[error("TOML serialize error: {0}")]
    TomlSer(#[from] toml::ser::Error),

    #[error("Git command failed (`{command}`): {stderr}")]
    Git {
        command: String,
        exit_code: Option<i32>,
        stderr: String,
    },

    #[error("Not a Git repository: {0}")]
    NotAGitRepo(PathBuf),

    #[error("Relay is not initialized in {0}. Run `rly init` first.")]
    NotInitialized(PathBuf),

    #[error("Workspace already exists: {0}")]
    WorkspaceAlreadyExists(String),

    #[error("Workspace not found: {0}")]
    WorkspaceNotFound(String),

    #[error("StateNode not found: {0}")]
    StateNodeNotFound(String),

    #[error("Ambiguous StateNode prefix: {0}")]
    AmbiguousStateNode(String),

    #[error("Invalid configuration: {0}")]
    Config(String),

    #[error("Verification failed: {0}")]
    Verification(String),

    #[error("Nothing to promote: {0}")]
    NothingToPromote(String),

    #[error("Canonical working tree is dirty: {0}")]
    DirtyWorkingTree(String),

    #[error("Workspace driver error: {0}")]
    Driver(String),

    #[error("Invalid argument: {0}")]
    InvalidArgument(String),
}

pub type Result<T> = std::result::Result<T, RlyError>;
