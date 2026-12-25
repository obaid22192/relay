pub mod api;
pub mod auth;
pub mod config;
pub mod error;
pub mod git;
pub mod runtime;
pub mod semantic;
pub mod store;
pub mod traits;
pub mod types;
pub mod workspace;

pub use api::*;
pub use auth::*;
pub use config::{
    daemon_lock_path, ensure_relay_dirs, find_repo_root, is_relay_config_path,
    list_team_blueprints, load_config, load_team_blueprint, relay_db_path, relay_dir, runtime_dir,
    save_team_blueprint, shadow_dir, teams_dir, workspaces_dir, write_default_config,
};
pub use error::{Result, RlyError};
pub use git::{
    check_git_version, ensure_supported_git, installed_git_version, parse_git_version,
    GitCliPlumbing, MIN_GIT_VERSION,
};
pub use runtime::*;
pub use semantic::*;
pub use store::{workspace_name_key, SqliteStateStore};
pub use traits::{
    GitPlumbing, PromoteCompiler, ShadowGate, StateStore, WorkspaceDriver, DAEMON_LOCK_FILE,
    DAEMON_NS_GATE_RUN, DAEMON_NS_OPEN_PROMPTS, DAEMON_NS_RELEASED_FILES, DAEMON_NS_SELF_HEAL,
    DAEMON_NS_TELEMETRY, INDEXES_SUBDIR, NODES_REF_PREFIX, RELAY_CONFIG_FILE, RELAY_DB_FILE,
    RELAY_DIR, RUNTIME_SUBDIR, SHADOW_MAIN_REF, SHADOW_SUBDIR, TEAMS_SUBDIR, WORKSPACES_SUBDIR,
};
pub use types::*;
pub use workspace::default_workspace_driver;
