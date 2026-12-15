use std::ffi::{CStr, CString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use crate::error::{Result, RlyError};
use crate::traits::{GitPlumbing, WorkspaceDriver};
use crate::types::{RelayConfig, WorkspaceDriverKind, WorkspaceEnv, WorkspaceRecord};
use crate::workspace::{
    build_env_shared, copy_ignored_files_shared, link_configured_dependencies,
    materialize_tracked_files_with,
};

extern "C" {
    fn clonefile(src: *const libc::c_char, dst: *const libc::c_char, flags: u32) -> libc::c_int;
}

#[derive(Debug, Clone)]
pub struct MacOsWorkspaceDriver {
    kind: WorkspaceDriverKind,
}

impl MacOsWorkspaceDriver {
    pub fn detect(repo_root: &Path) -> Self {
        let kind = if is_apfs_volume(repo_root) {
            WorkspaceDriverKind::MacOsApfs
        } else {
            WorkspaceDriverKind::PortableFallback
        };
        Self { kind }
    }

    fn clone_or_copy_file(&self, src: &Path, dst: &Path) -> Result<()> {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }

        if self.kind == WorkspaceDriverKind::MacOsApfs {
            if dst.exists() {
                let _ = fs::remove_file(dst);
            }
            if let (Ok(c_src), Ok(c_dst)) = (
                CString::new(src.as_os_str().as_bytes()),
                CString::new(dst.as_os_str().as_bytes()),
            ) {
                let rc = unsafe { clonefile(c_src.as_ptr(), c_dst.as_ptr(), 0) };
                if rc == 0 {
                    return Ok(());
                }
            }
        }

        fs::copy(src, dst)?;
        Ok(())
    }
}

impl WorkspaceDriver for MacOsWorkspaceDriver {
    fn kind(&self) -> WorkspaceDriverKind {
        self.kind
    }

    fn materialize(
        &self,
        repo_root: &Path,
        workspace_path: &Path,
        tree_sha: &str,
        git: &dyn GitPlumbing,
        config: &RelayConfig,
    ) -> Result<()> {
        materialize_tracked_files_with(repo_root, workspace_path, tree_sha, git, |src, dst| {
            self.clone_or_copy_file(src, dst)
        })?;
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

fn is_apfs_volume(path: &Path) -> bool {
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return false;
    }
    let fs_type = unsafe { CStr::from_ptr(stat.f_fstypename.as_ptr()) };
    fs_type
        .to_str()
        .map(|s| s.eq_ignore_ascii_case("apfs"))
        .unwrap_or(false)
}
