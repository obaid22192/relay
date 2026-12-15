use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use crate::error::{Result, RlyError};
use crate::traits::{GitPlumbing, WorkspaceDriver};
use crate::types::{RelayConfig, WorkspaceDriverKind, WorkspaceEnv, WorkspaceRecord};
use crate::workspace::{
    build_env_shared, copy_ignored_files_shared, link_configured_dependencies,
    materialize_tracked_files_with,
};

/// Linux `FICLONE` ioctl (`_IOW(0x94, 9, int)`).
const FICLONE: libc::c_ulong = 0x4004_9409;

const BTRFS_SUPER_MAGIC: i64 = 0x9123_683E;
const XFS_SUPER_MAGIC: i64 = 0x5846_5342;
const OCFS2_SUPER_MAGIC: i64 = 0x7461_636F;
const BCACHEFS_SUPER_MAGIC: i64 = 0xCA45_1A4E;

#[derive(Debug, Clone)]
pub struct LinuxWorkspaceDriver {
    kind: WorkspaceDriverKind,
}

impl LinuxWorkspaceDriver {
    pub fn detect(repo_root: &Path) -> Self {
        let kind = if supports_reflink_fs(repo_root) {
            WorkspaceDriverKind::LinuxReflink
        } else {
            WorkspaceDriverKind::PortableFallback
        };
        Self { kind }
    }

    fn clone_or_copy_file(&self, src: &Path, dst: &Path) -> Result<()> {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }

        if self.kind == WorkspaceDriverKind::LinuxReflink {
            if ficlone_file(src, dst).is_ok() {
                return Ok(());
            }
            let _ = fs::remove_file(dst);
        }

        fs::copy(src, dst)?;
        Ok(())
    }
}

impl WorkspaceDriver for LinuxWorkspaceDriver {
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

fn supports_reflink_fs(path: &Path) -> bool {
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return false;
    }
    matches!(
        stat.f_type as i64,
        BTRFS_SUPER_MAGIC | XFS_SUPER_MAGIC | OCFS2_SUPER_MAGIC | BCACHEFS_SUPER_MAGIC
    )
}

fn ficlone_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    let src_file = File::open(src)?;
    let perms = src_file.metadata()?.permissions();
    let dst_file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(dst)?;
    let rc = unsafe { libc::ioctl(dst_file.as_raw_fd(), FICLONE as _, src_file.as_raw_fd()) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let _ = fs::set_permissions(dst, perms);
    Ok(())
}
