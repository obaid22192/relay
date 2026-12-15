use std::path::{Path, PathBuf};

use crate::error::Result;
use crate::traits::{GitPlumbing, WorkspaceDriver};
use crate::types::{RelayConfig, WorkspaceDriverKind, WorkspaceEnv, WorkspaceRecord};
use crate::workspace::{
    build_env_shared, copy_ignored_files_shared, copy_single_file_safe,
    link_configured_dependencies, materialize_tracked_files_with,
};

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
        repo_root: &Path,
        workspace_path: &Path,
        tree_sha: &str,
        git: &dyn GitPlumbing,
        config: &RelayConfig,
    ) -> Result<()> {
        materialize_tracked_files_with(
            repo_root,
            workspace_path,
            tree_sha,
            git,
            copy_single_file_safe,
        )?;
        self.copy_ignored_files(repo_root, workspace_path, &config.workspace.copy_ignored)?;
        link_configured_dependencies(
            self,
            repo_root,
            workspace_path,
            &config.workspace.link_dependencies,
        )?;
        Ok(())
    }

    fn link_dependency(&self, source_dir: &Path, target_dir: &Path) -> Result<()> {
        #[cfg(windows)]
        {
            crate::workspace::windows::create_ntfs_junction(source_dir, target_dir)
        }
        #[cfg(unix)]
        {
            use crate::error::RlyError;
            use std::fs;
            use std::os::unix::fs::symlink;

            if !source_dir.is_dir() {
                return Err(RlyError::Driver(format!(
                    "cannot create symlink: source directory does not exist: {}",
                    source_dir.display()
                )));
            }
            let abs_source = if source_dir.is_absolute() {
                source_dir.to_path_buf()
            } else {
                std::env::current_dir()?.join(source_dir)
            };
            if let Some(parent) = target_dir.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
            if target_dir.symlink_metadata().is_ok() {
                if target_dir.symlink_metadata()?.file_type().is_symlink() {
                    return Ok(());
                }
                return Err(RlyError::Driver(format!(
                    "cannot create symlink: target path already exists: {}",
                    target_dir.display()
                )));
            }
            symlink(&abs_source, target_dir).map_err(|err| {
                RlyError::Driver(format!(
                    "failed to symlink `{}` -> `{}`: {err}",
                    target_dir.display(),
                    abs_source.display()
                ))
            })
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = (source_dir, target_dir);
            Err(crate::error::RlyError::Driver(
                "dependency linking is not supported on this platform".to_string(),
            ))
        }
    }

    fn copy_ignored_files(
        &self,
        repo_root: &Path,
        workspace_path: &Path,
        patterns: &[String],
    ) -> Result<Vec<PathBuf>> {
        copy_ignored_files_shared(repo_root, workspace_path, patterns)
    }

    fn build_env(&self, workspace: &WorkspaceRecord, config: &RelayConfig) -> WorkspaceEnv {
        build_env_shared(workspace, config)
    }
}
