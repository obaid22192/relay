use std::ffi::c_void;
use std::os::windows::io::AsRawHandle;
use std::process::Child;
use std::ptr;

use rly_core::{Result, RlyError};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ACCESS_DENIED, HANDLE, INVALID_HANDLE_VALUE, STILL_ACTIVE,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// Platform-specific process tree guard backed by a Windows Job Object configured with
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
#[derive(Debug)]
pub(crate) struct PlatformGuard {
    pid: u32,
    /// Stored as `isize` so `ProcessTreeGuard` remains `Send + Sync`. `0` indicates closed.
    job_handle: isize,
}

impl PlatformGuard {
    /// Create a Windows Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` and assign
    /// `child` to it so all descendant processes belong to the same job.
    pub(crate) fn attach_child(child: &Child) -> Result<Self> {
        let pid = child.id();
        let child_handle = child.as_raw_handle() as HANDLE;
        Self::create_and_assign(pid, child_handle)
    }

    fn create_and_assign(pid: u32, process_handle: HANDLE) -> Result<Self> {
        // SAFETY: Passing null security attributes and null name creates an anonymous Job Object.
        let job: HANDLE = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if job.is_null() || job == INVALID_HANDLE_VALUE {
            return Err(RlyError::Runtime(format!(
                "CreateJobObjectW failed with Win32 error {}",
                unsafe { GetLastError() }
            )));
        }

        // SAFETY: Zero-initialized struct is valid for JOBOBJECT_EXTENDED_LIMIT_INFORMATION.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

        let ok = unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast::<c_void>(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            unsafe {
                CloseHandle(job);
            }
            return Err(RlyError::Runtime(format!(
                "SetInformationJobObject(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE) failed with Win32 error {err}"
            )));
        }

        let assigned = unsafe { AssignProcessToJobObject(job, process_handle) };
        if assigned == 0 {
            let err = unsafe { GetLastError() };
            // If the child already exited before assignment, treat as benign and keep handle closed.
            if !is_pid_alive(pid) {
                unsafe {
                    CloseHandle(job);
                }
                return Ok(Self { pid, job_handle: 0 });
            }
            unsafe {
                CloseHandle(job);
            }
            return Err(RlyError::Runtime(format!(
                "AssignProcessToJobObject(pid={pid}) failed with Win32 error {err}"
            )));
        }

        Ok(Self {
            pid,
            job_handle: job as isize,
        })
    }

    pub(crate) fn pid(&self) -> u32 {
        self.pid
    }

    pub(crate) fn terminate(&mut self) -> Result<()> {
        if self.job_handle == 0 {
            return Ok(());
        }
        let job = self.job_handle as HANDLE;
        self.job_handle = 0;

        // SAFETY: `job` is a live Job Object handle owned exclusively by this guard.
        let term_ok = unsafe { TerminateJobObject(job, 1) };
        let term_err = if term_ok == 0 {
            Some(unsafe { GetLastError() })
        } else {
            None
        };

        // Always close the handle so JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE is enforced.
        unsafe {
            CloseHandle(job);
        }

        if let Some(err) = term_err {
            if is_pid_alive(self.pid) {
                return Err(RlyError::Runtime(format!(
                    "TerminateJobObject(pid={}) failed with Win32 error {err}",
                    self.pid
                )));
            }
        }
        Ok(())
    }
}

impl Drop for PlatformGuard {
    fn drop(&mut self) {
        let _ = self.terminate();
    }
}

/// Check whether an OS process with `pid` is currently alive on Windows using
/// `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` and `GetExitCodeProcess == STILL_ACTIVE`.
pub(crate) fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }

    // SAFETY: Standard Win32 query on a numeric PID; handle is always closed before returning.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        let err = unsafe { GetLastError() };
        // If access is denied, the process exists under another privilege level.
        return err == ERROR_ACCESS_DENIED;
    }

    let mut exit_code: u32 = 0;
    let ok = unsafe { GetExitCodeProcess(handle, &raw mut exit_code) };
    unsafe {
        CloseHandle(handle);
    }
    if ok == 0 {
        return false;
    }
    exit_code == STILL_ACTIVE as u32
}

/// See [`crate::process::detach_from_terminal`]. Nothing on Windows: a process started from a
/// console stays attached to it, and closing that console window ends it (`KNOWN-LIMITS.md`
/// 6.18).
pub(crate) fn detach_from_terminal(_cmd: &mut std::process::Command) {}

/// Resolve bare CLI names on Windows (e.g., `claude` -> `claude.cmd` / `claude.exe`) when not
/// passed as an explicit path.
pub(crate) fn resolve_program(program: &str) -> std::path::PathBuf {
    let path = std::path::Path::new(program);
    if path.components().count() > 1 || path.extension().is_some() {
        return path.to_path_buf();
    }
    if let Some(path_env) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_env) {
            for ext in ["exe", "cmd", "bat"] {
                let candidate = dir.join(format!("{program}.{ext}"));
                if candidate.is_file() {
                    return candidate;
                }
            }
        }
    }
    path.to_path_buf()
}

/// On Windows, Rust's `std::process::Command` rejects `\r`/`\n` inside arguments passed to
/// `.cmd`/`.bat` batch wrappers (CVE-2024-24576 hardening). Flatten newlines only when the
/// resolved target is a batch script while leaving native `.exe` arguments untouched.
pub(crate) fn prepare_args(program: &std::path::Path, args: &[String]) -> Vec<String> {
    let is_batch = program
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
        .unwrap_or(false);
    if !is_batch {
        return args.to_vec();
    }
    args.iter()
        .map(|arg| {
            if arg.contains('\n') || arg.contains('\r') {
                arg.replace("\r\n", " | ")
                    .replace('\n', " | ")
                    .replace('\r', " ")
            } else {
                arg.clone()
            }
        })
        .collect()
}
