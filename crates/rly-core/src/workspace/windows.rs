use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceW, GetVolumeInformationW, GetVolumePathNameW,
};
use windows_sys::Win32::System::Ioctl::{
    DUPLICATE_EXTENTS_DATA, FSCTL_DUPLICATE_EXTENTS_TO_FILE,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

use crate::error::{Result, RlyError};
use crate::traits::{GitPlumbing, WorkspaceDriver};
use crate::types::{RelayConfig, WorkspaceDriverKind, WorkspaceEnv, WorkspaceRecord};
use crate::workspace::{
    build_env_shared, copy_ignored_files_shared, link_configured_dependencies,
    materialize_tracked_files_with, strip_windows_extended_prefix, to_fs_path,
};

/// Win32 volume flag indicating ReFS block cloning (`FSCTL_DUPLICATE_EXTENTS_TO_FILE`).
const FILE_SUPPORTS_BLOCK_REFCOUNTING: u32 = 0x0800_0000;
const DEFAULT_CLUSTER_SIZE: u64 = 4096;

#[derive(Debug, Clone)]
pub struct WindowsWorkspaceDriver {
    kind: WorkspaceDriverKind,
    cluster_size: u64,
}

impl WindowsWorkspaceDriver {
    /// Detect whether `repo_root` resides on a ReFS volume supporting
    /// `FSCTL_DUPLICATE_EXTENTS_TO_FILE` block cloning; otherwise fall back
    /// automatically to `WindowsNtfsFallback` parallel copy.
    pub fn detect(repo_root: &Path) -> Self {
        let (supports_refs_volume, cluster_size) = query_volume_refs_capabilities(repo_root);
        if !supports_refs_volume {
            return Self {
                kind: WorkspaceDriverKind::WindowsNtfsFallback,
                cluster_size,
            };
        }

        if probe_refs_duplicate_extents(repo_root, cluster_size) {
            Self {
                kind: WorkspaceDriverKind::WindowsReFs,
                cluster_size,
            }
        } else {
            Self {
                kind: WorkspaceDriverKind::WindowsNtfsFallback,
                cluster_size,
            }
        }
    }

    /// Construct a driver explicitly configured for NTFS parallel fallback.
    pub fn ntfs_fallback() -> Self {
        Self {
            kind: WorkspaceDriverKind::WindowsNtfsFallback,
            cluster_size: DEFAULT_CLUSTER_SIZE,
        }
    }

    fn clone_or_copy_file(&self, src: &Path, dst: &Path) -> Result<()> {
        let fs_src = to_fs_path(src);
        let fs_dst = to_fs_path(dst);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(to_fs_path(parent))?;
        }

        if self.kind == WorkspaceDriverKind::WindowsReFs {
            if duplicate_extents_file(&fs_src, &fs_dst, self.cluster_size).is_ok() {
                return Ok(());
            }
            // Clean up any partial target before falling back to standard copy.
            let _ = fs::remove_file(&fs_dst);
        }

        fs::copy(&fs_src, &fs_dst)?;
        Ok(())
    }
}

impl WorkspaceDriver for WindowsWorkspaceDriver {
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
        create_ntfs_junction(source_dir, target_dir)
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

/// Create a non-Admin NTFS Directory Junction (`target_dir` -> `source_dir`).
pub(crate) fn create_ntfs_junction(source_dir: &Path, target_dir: &Path) -> Result<()> {
    let fs_source = to_fs_path(source_dir);
    if !fs_source.is_dir() {
        return Err(RlyError::Driver(format!(
            "cannot create NTFS junction: source directory does not exist: {}",
            source_dir.display()
        )));
    }

    let abs_source = if source_dir.is_absolute() {
        PathBuf::from(strip_windows_extended_prefix(&source_dir.to_string_lossy()))
    } else {
        let cwd = std::env::current_dir()?;
        PathBuf::from(strip_windows_extended_prefix(
            &cwd.join(source_dir).to_string_lossy(),
        ))
    };

    if let Some(parent) = target_dir.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(to_fs_path(parent))?;
        }
    }

    let fs_target = to_fs_path(target_dir);
    if fs_target.exists() {
        if junction::exists(&fs_target).unwrap_or(false) {
            return Ok(());
        }
        return Err(RlyError::Driver(format!(
            "cannot create NTFS junction: target path already exists: {}",
            target_dir.display()
        )));
    }

    junction::create(&abs_source, &fs_target).map_err(|err| {
        RlyError::Driver(format!(
            "failed to create NTFS junction `{}` -> `{}`: {err}",
            target_dir.display(),
            abs_source.display()
        ))
    })
}

fn to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

fn query_volume_refs_capabilities(path: &Path) -> (bool, u64) {
    let probe_path = if path.exists() {
        path.to_path_buf()
    } else if let Some(parent) = path.parent() {
        parent.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd,
            Err(_) => return (false, DEFAULT_CLUSTER_SIZE),
        }
    };

    let wide_input = to_wide_null(probe_path.as_os_str());
    let mut vol_buf = vec![0u16; 1024];
    let ok = unsafe {
        GetVolumePathNameW(
            wide_input.as_ptr(),
            vol_buf.as_mut_ptr(),
            vol_buf.len() as u32,
        )
    };
    if ok == 0 {
        return (false, DEFAULT_CLUSTER_SIZE);
    }

    let mut fs_flags: u32 = 0;
    let mut fs_name_buf = [0u16; 64];
    let info_ok = unsafe {
        GetVolumeInformationW(
            vol_buf.as_ptr(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            &mut fs_flags,
            fs_name_buf.as_mut_ptr(),
            fs_name_buf.len() as u32,
        )
    };
    if info_ok == 0 {
        return (false, DEFAULT_CLUSTER_SIZE);
    }

    let name_len = fs_name_buf
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(fs_name_buf.len());
    let fs_name = String::from_utf16_lossy(&fs_name_buf[..name_len]);

    let mut sectors_per_cluster: u32 = 0;
    let mut bytes_per_sector: u32 = 0;
    let mut free_clusters: u32 = 0;
    let mut total_clusters: u32 = 0;
    let cluster_size = unsafe {
        if GetDiskFreeSpaceW(
            vol_buf.as_ptr(),
            &mut sectors_per_cluster,
            &mut bytes_per_sector,
            &mut free_clusters,
            &mut total_clusters,
        ) != 0
            && sectors_per_cluster > 0
            && bytes_per_sector > 0
        {
            u64::from(sectors_per_cluster) * u64::from(bytes_per_sector)
        } else {
            DEFAULT_CLUSTER_SIZE
        }
    };

    let supports_refs =
        fs_name.eq_ignore_ascii_case("ReFS") || (fs_flags & FILE_SUPPORTS_BLOCK_REFCOUNTING) != 0;
    (supports_refs, cluster_size)
}

fn probe_refs_duplicate_extents(repo_root: &Path, cluster_size: u64) -> bool {
    if !repo_root.is_dir() {
        return false;
    }
    let nonce = crate::types::new_ulid();
    let src_path = repo_root.join(format!(".rly_refs_probe_src_{nonce}.tmp"));
    let dst_path = repo_root.join(format!(".rly_refs_probe_dst_{nonce}.tmp"));

    let probe_len = cluster_size.max(DEFAULT_CLUSTER_SIZE) as usize;
    let payload = vec![0x5Au8; probe_len];
    let result = (|| -> io::Result<()> {
        fs::write(&src_path, &payload)?;
        duplicate_extents_file(&src_path, &dst_path, cluster_size)?;
        Ok(())
    })();

    let _ = fs::remove_file(&src_path);
    let _ = fs::remove_file(&dst_path);
    result.is_ok()
}

fn duplicate_extents_file(src: &Path, dst: &Path, cluster_size: u64) -> io::Result<()> {
    let src_file = File::open(src)?;
    let src_len = src_file.metadata()?.len();

    let dst_file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(dst)?;

    if src_len == 0 {
        return Ok(());
    }

    dst_file.set_len(src_len)?;

    let cluster = cluster_size.max(DEFAULT_CLUSTER_SIZE);
    let aligned_len = src_len
        .checked_add(cluster - 1)
        .map(|n| (n / cluster) * cluster)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "file size overflow"))?;

    let byte_count = i64::try_from(aligned_len)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "file too large for clone"))?;

    let dup_data = DUPLICATE_EXTENTS_DATA {
        FileHandle: src_file.as_raw_handle() as HANDLE,
        SourceFileOffset: 0,
        TargetFileOffset: 0,
        ByteCount: byte_count,
    };

    let mut bytes_returned: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(
            dst_file.as_raw_handle() as HANDLE,
            FSCTL_DUPLICATE_EXTENTS_TO_FILE,
            (&dup_data as *const DUPLICATE_EXTENTS_DATA).cast(),
            size_of::<DUPLICATE_EXTENTS_DATA>() as u32,
            null_mut(),
            0,
            &mut bytes_returned,
            null_mut(),
        )
    };

    if ok == 0 {
        return Err(io::Error::last_os_error());
    }

    // Ensure exact logical EOF matches source length.
    dst_file.set_len(src_len)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn detect_returns_valid_windows_driver_kind() {
        let dir = tempdir().unwrap();
        let driver = WindowsWorkspaceDriver::detect(dir.path());
        assert!(matches!(
            driver.kind(),
            WorkspaceDriverKind::WindowsReFs | WorkspaceDriverKind::WindowsNtfsFallback
        ));
    }

    #[test]
    fn creates_non_admin_ntfs_directory_junction_and_resolves_contents() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("node_modules");
        let dst = dir.path().join("workspaces/ws-1/node_modules");
        fs::create_dir_all(src.join("zod")).unwrap();
        fs::write(src.join("zod/index.js"), "export const v = 4;\n").unwrap();

        let driver = WindowsWorkspaceDriver::detect(dir.path());
        driver.link_dependency(&src, &dst).unwrap();

        assert!(junction::exists(&dst).unwrap());
        assert_eq!(
            fs::read_to_string(dst.join("zod/index.js")).unwrap(),
            "export const v = 4;\n"
        );

        // Idempotent when junction already exists.
        driver.link_dependency(&src, &dst).unwrap();

        // Removing the junction does not delete the source directory contents.
        junction::delete(&dst).unwrap();
        fs::remove_dir(&dst).unwrap();
        assert!(src.join("zod/index.js").exists());
    }

    #[test]
    fn windows_driver_copies_files_at_paths_over_260_chars() {
        let dir = tempdir().unwrap();
        let driver = WindowsWorkspaceDriver::detect(dir.path());

        let deep_rel = PathBuf::from("d1_aaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            .join("d2_bbbbbbbbbbbbbbbbbbbbbbbbbbbb")
            .join("d3_cccccccccccccccccccccccccccc")
            .join("d4_dddddddddddddddddddddddddddd")
            .join("d5_eeeeeeeeeeeeeeeeeeeeeeeeeeee")
            .join("d6_ffffffffffffffffffffffffffff")
            .join("d7_gggggggggggggggggggggggggggg")
            .join("d8_hhhhhhhhhhhhhhhhhhhhhhhhhhhh")
            .join("deep.rs");

        let src = dir.path().join("src").join(&deep_rel);
        let dst = dir.path().join("dst").join(&deep_rel);
        assert!(src.to_string_lossy().len() > 260);
        assert!(dst.to_string_lossy().len() > 260);

        let fs_src = to_fs_path(&src);
        fs::create_dir_all(fs_src.parent().unwrap()).unwrap();
        fs::write(&fs_src, "pub fn ok() -> bool { true }\n").unwrap();

        driver.clone_or_copy_file(&src, &dst).unwrap();
        assert_eq!(
            fs::read_to_string(to_fs_path(&dst)).unwrap(),
            "pub fn ok() -> bool { true }\n"
        );
    }
}
