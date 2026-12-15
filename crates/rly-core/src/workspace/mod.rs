pub mod fallback;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(windows)]
pub mod windows;

use std::path::Path;

use crate::traits::WorkspaceDriver;

/// Select the best available cross-platform `WorkspaceDriver` for `repo_root`.
pub fn default_workspace_driver(repo_root: &Path) -> Box<dyn WorkspaceDriver> {
    #[cfg(windows)]
    {
        Box::new(windows::WindowsWorkspaceDriver::detect(repo_root))
    }
    #[cfg(target_os = "macos")]
    {
        Box::new(macos::MacOsWorkspaceDriver::detect(repo_root))
    }
    #[cfg(target_os = "linux")]
    {
        Box::new(linux::LinuxWorkspaceDriver::detect(repo_root))
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = repo_root;
        Box::new(fallback::FallbackWorkspaceDriver::new())
    }
}
