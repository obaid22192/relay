use std::path::{Path, PathBuf};

use crate::error::Result;
use crate::traits::{RELAY_DB_FILE, RELAY_DIR, SHADOW_SUBDIR, WORKSPACES_SUBDIR};
use crate::types::{RelayConfig, TeamBlueprint};

pub fn relay_dir(repo_root: &Path) -> PathBuf {
    repo_root.join(RELAY_DIR)
}

pub fn relay_db_path(repo_root: &Path) -> PathBuf {
    relay_dir(repo_root).join(RELAY_DB_FILE)
}

pub fn workspaces_dir(repo_root: &Path) -> PathBuf {
    relay_dir(repo_root).join(WORKSPACES_SUBDIR)
}

pub fn shadow_dir(repo_root: &Path) -> PathBuf {
    relay_dir(repo_root).join(SHADOW_SUBDIR)
}

pub fn find_repo_root(_start: &Path) -> Result<PathBuf> {
    unimplemented!("vcs-core: implement config::find_repo_root")
}

pub fn ensure_relay_dirs(_repo_root: &Path) -> Result<()> {
    unimplemented!("vcs-core: implement config::ensure_relay_dirs")
}

pub fn load_config(_repo_root: &Path) -> Result<RelayConfig> {
    unimplemented!("vcs-core: implement config::load_config")
}

pub fn write_default_config(_repo_root: &Path, _config: &RelayConfig) -> Result<PathBuf> {
    unimplemented!("vcs-core: implement config::write_default_config")
}

pub fn load_team_blueprint(_repo_root: &Path, _name: &str) -> Result<TeamBlueprint> {
    unimplemented!("vcs-core: implement config::load_team_blueprint")
}

pub fn list_team_blueprints(_repo_root: &Path) -> Result<Vec<TeamBlueprint>> {
    unimplemented!("vcs-core: implement config::list_team_blueprints")
}
