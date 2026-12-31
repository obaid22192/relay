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

    /// Holds the whole sentence (`store::ambiguous_state_node`).
    #[error("Ambiguous StateNode prefix: {0}")]
    AmbiguousStateNode(String),

    #[error("Invalid configuration: {0}")]
    Config(String),

    #[error("Verification failed: {0}")]
    Verification(String),

    /// A promote was refused: the tree it would commit has no green verification run (the
    /// target branch moved since the gate ran, or a selective promote was only verified
    /// together with other work), or the chosen states conflict with the target. Nothing is
    /// committed; the next gate run re-verifies the exact tree.
    #[error("Promote conflict: {0}")]
    PromoteConflict(String),

    /// A promote moved the target branch and recorded it, but could not bring the checkout
    /// of that branch in line (local changes to the same files, or a locked index). The
    /// commit exists; only the working tree and index are behind. The text says what to do.
    #[error("Promoted, but the checkout was not updated: {0}")]
    CheckoutNotSynced(String),

    /// The tree to promote changes `relay.toml` or a team blueprint and the request did not
    /// allow it. The text lists the paths.
    #[error("Promote would change Relay's configuration: {0}")]
    PromoteConfigChange(String),

    #[error("Nothing to promote: {0}")]
    NothingToPromote(String),

    #[error("Canonical working tree is dirty: {0}")]
    DirtyWorkingTree(String),

    #[error("Workspace driver error: {0}")]
    Driver(String),

    #[error("Invalid argument: {0}")]
    InvalidArgument(String),

    #[error("Runtime error: {0}")]
    Runtime(String),

    #[error("Daemon error: {0}")]
    Daemon(String),

    #[error("Authentication error: {0}")]
    Auth(String),

    #[error("MCP protocol error: {0}")]
    Mcp(String),

    #[error("Agent not found: {0}")]
    AgentNotFound(String),

    #[error("Supervised approval required ({approval_id}): {reason}")]
    ApprovalRequired { approval_id: String, reason: String },

    #[error("Handoff error: {0}")]
    Handoff(String),
}

pub type Result<T> = std::result::Result<T, RlyError>;
