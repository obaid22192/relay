use std::path::{Path, PathBuf};

use crate::error::Result;
use crate::traits::{GitPlumbing, WorkspaceDriver};
use crate::types::{RelayConfig, WorkspaceDriverKind, WorkspaceEnv, WorkspaceRecord};

#[derive(Debug, Default, Clone)]
pub struct FallbackWorkspaceDriver;

impl FallbackWorkspaceDriver {
    pub fn new() -> Self {
        Self
    }
}

impl WorkspaceDriver for FallbackWorkspaceDriver {
    fn kind(&self) -> WorkspaceDriverKind {
        WorkspaceDriverKind::PortableFallback
    }

    fn materialize(
        &self,
        _repo_root: &Path,
        _workspace_path: &Path,
        _tree_sha: &str,
        _git: &dyn GitPlumbing,
        _config: &RelayConfig,
    ) -> Result<()> {
        unimplemented!("vcs-core: implement FallbackWorkspaceDriver::materialize")
    }

    fn link_dependency(&self, _source_dir: &Path, _target_dir: &Path) -> Result<()> {
        unimplemented!("vcs-core: implement FallbackWorkspaceDriver::link_dependency")
    }

    fn copy_ignored_files(
        &self,
        _repo_root: &Path,
        _workspace_path: &Path,
        _patterns: &[String],
    ) -> Result<Vec<PathBuf>> {
        unimplemented!("vcs-core: implement FallbackWorkspaceDriver::copy_ignored_files")
    }

    fn build_env(&self, _workspace: &WorkspaceRecord, _config: &RelayConfig) -> WorkspaceEnv {
        unimplemented!("vcs-core: implement FallbackWorkspaceDriver::build_env")
    }
}
