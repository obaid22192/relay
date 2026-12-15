use std::path::{Path, PathBuf};

use crate::error::Result;
use crate::traits::{GitPlumbing, WorkspaceDriver};
use crate::types::{RelayConfig, WorkspaceDriverKind, WorkspaceEnv, WorkspaceRecord};

#[derive(Debug, Clone)]
pub struct WindowsWorkspaceDriver {
    kind: WorkspaceDriverKind,
}

impl WindowsWorkspaceDriver {
    pub fn detect(_repo_root: &Path) -> Self {
        Self {
            kind: WorkspaceDriverKind::WindowsNtfsFallback,
        }
    }
}

impl WorkspaceDriver for WindowsWorkspaceDriver {
    fn kind(&self) -> WorkspaceDriverKind {
        self.kind
    }

    fn materialize(
        &self,
        _repo_root: &Path,
        _workspace_path: &Path,
        _tree_sha: &str,
        _git: &dyn GitPlumbing,
        _config: &RelayConfig,
    ) -> Result<()> {
        unimplemented!("vcs-core: implement WindowsWorkspaceDriver::materialize")
    }

    fn link_dependency(&self, _source_dir: &Path, _target_dir: &Path) -> Result<()> {
        unimplemented!("vcs-core: implement WindowsWorkspaceDriver::link_dependency")
    }

    fn copy_ignored_files(
        &self,
        _repo_root: &Path,
        _workspace_path: &Path,
        _patterns: &[String],
    ) -> Result<Vec<PathBuf>> {
        unimplemented!("vcs-core: implement WindowsWorkspaceDriver::copy_ignored_files")
    }

    fn build_env(&self, _workspace: &WorkspaceRecord, _config: &RelayConfig) -> WorkspaceEnv {
        unimplemented!("vcs-core: implement WindowsWorkspaceDriver::build_env")
    }
}
