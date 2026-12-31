use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use rly_core::{Result, RlyError};

/// Platform-specific process tree guard backed by a Unix process group (`setpgid` + `killpg`).
#[derive(Debug)]
pub(crate) struct PlatformGuard {
    pid: u32,
    terminated: bool,
}

impl PlatformGuard {
    /// Configure `cmd` so the spawned child becomes the leader of a new process group.
    pub(crate) fn configure_command(cmd: &mut Command) {
        // SAFETY: `libc::setpgid` is async-signal-safe and called before exec.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    pub(crate) fn attach_child(child: &Child) -> Result<Self> {
        Ok(Self {
            pid: child.id(),
            terminated: false,
        })
    }

    pub(crate) fn pid(&self) -> u32 {
        self.pid
    }

    pub(crate) fn terminate(&mut self) -> Result<()> {
        if self.terminated || self.pid == 0 {
            return Ok(());
        }
        self.terminated = true;

        let Ok(pgid) = libc::pid_t::try_from(self.pid) else {
            return Ok(());
        };

        // First send SIGTERM to the entire process group, wait briefly, then escalate to SIGKILL.
        // Only an empty group (ESRCH) ends this early: descendants that ignore SIGTERM can outlive
        // the leader.
        let rc_term = unsafe { libc::killpg(pgid, libc::SIGTERM) };
        if rc_term != 0 {
            let err = std::io::Error::last_os_error();
            if group_is_gone(&err) {
                return Ok(());
            }
        }

        let deadline = Instant::now() + Duration::from_millis(100);
        while Instant::now() < deadline {
            // Signal 0 only checks whether the group still has members.
            let rc_probe = unsafe { libc::killpg(pgid, 0) };
            if rc_probe != 0 && group_is_gone(&std::io::Error::last_os_error()) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        let rc_kill = unsafe { libc::killpg(pgid, libc::SIGKILL) };
        if rc_kill != 0 {
            let err = std::io::Error::last_os_error();
            if !group_is_gone(&err) {
                return Err(RlyError::Runtime(format!(
                    "killpg(pgid={pgid}, SIGKILL) failed: {err}"
                )));
            }
        }
        Ok(())
    }
}

/// Whether a failed `killpg` means the group has nobody left to signal. Linux answers `ESRCH`.
/// macOS answers `EPERM` when every member has exited and is only waiting to be reaped.
fn group_is_gone(err: &std::io::Error) -> bool {
    let code = err.raw_os_error();
    code == Some(libc::ESRCH) || (cfg!(target_os = "macos") && code == Some(libc::EPERM))
}

impl Drop for PlatformGuard {
    fn drop(&mut self) {
        let _ = self.terminate();
    }
}

/// Check whether an OS process with `pid` is currently alive on Unix using `kill(pid, 0)`.
pub(crate) fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    let rc = unsafe { libc::kill(raw_pid, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

pub(crate) fn resolve_program(program: &str) -> std::path::PathBuf {
    std::path::PathBuf::from(program)
}

/// See [`crate::process::detach_from_terminal`]: a session of its own, so no controlling
/// terminal and no place in the process group that the terminal signals.
pub(crate) fn detach_from_terminal(cmd: &mut Command) {
    // SAFETY: `libc::setsid` is async-signal-safe and called before exec. The child of a fork
    // leads no process group, so it may start a session.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

pub(crate) fn prepare_args(_program: &std::path::Path, args: &[String]) -> Vec<String> {
    args.to_vec()
}
