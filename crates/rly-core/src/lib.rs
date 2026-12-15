pub mod config;
pub mod error;
pub mod git;
pub mod store;
pub mod traits;
pub mod types;
pub mod workspace;

pub use config::{
    ensure_relay_dirs, find_repo_root, list_team_blueprints, load_config, load_team_blueprint,
    relay_db_path, relay_dir, shadow_dir, workspaces_dir, write_default_config,
};
pub use error::{Result, RlyError};
pub use git::GitCliPlumbing;
pub use store::SqliteStateStore;
pub use traits::{
    GitPlumbing, PromoteCompiler, ShadowGate, StateStore, WorkspaceDriver, INDEXES_SUBDIR,
    NODES_REF_PREFIX, RELAY_CONFIG_FILE, RELAY_DB_FILE, RELAY_DIR, SHADOW_MAIN_REF, SHADOW_SUBDIR,
    TEAMS_SUBDIR, WORKSPACES_SUBDIR,
};
pub use types::*;
pub use workspace::default_workspace_driver;
