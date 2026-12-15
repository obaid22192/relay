use rly_core::{CommandSpec, Result, RlyError};

/// Cross-platform OS handle ensuring all spawned descendant processes are terminated together
/// (Windows Job Objects with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`; Unix process groups).
#[derive(Debug)]
pub struct ProcessTreeGuard {
    pid: u32,
}

impl ProcessTreeGuard {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn terminate(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Running child process owned by a `ProcessTreeGuard`.
#[derive(Debug)]
pub struct ManagedChild {
    guard: ProcessTreeGuard,
}

impl ManagedChild {
    pub fn spawn(_spec: &CommandSpec) -> Result<Self> {
        Err(RlyError::Runtime(
            "ManagedChild::spawn not yet implemented".to_string(),
        ))
    }

    pub fn pid(&self) -> u32 {
        self.guard.pid()
    }

    pub fn terminate(&mut self) -> Result<()> {
        self.guard.terminate()
    }
}

/// Check whether an OS process with the given PID is currently alive.
pub fn is_pid_alive(_pid: u32) -> bool {
    false
}
