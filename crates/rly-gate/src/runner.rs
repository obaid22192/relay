use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rly_core::{Result, RlyError};

/// Result of running a verification command inside `.relay/shadow/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandExecution {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
    pub timed_out: bool,
}

/// Run `command` in `working_dir` using `cmd /C` on Windows and `sh -c` on Unix.
///
/// An empty or whitespace-only command succeeds immediately with exit code `0`.
pub fn run_verification_command(
    working_dir: &Path,
    command: &str,
    timeout_secs: u64,
    extra_env: &BTreeMap<String, String>,
) -> Result<CommandExecution> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Ok(CommandExecution {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
            duration_ms: 0,
            timed_out: false,
        });
    }

    let start = Instant::now();
    let mut cmd = build_shell_command(trimmed);
    cmd.current_dir(working_dir)
        .env("RLY_WORKSPACE_ID", "shadow")
        .envs(extra_env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| {
        RlyError::Verification(format!(
            "failed to spawn verification command `{trimmed}` in `{}`: {e}",
            working_dir.display()
        ))
    })?;

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    let stdout_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut out) = stdout_pipe {
            let _ = out.read_to_end(&mut buf);
        }
        buf
    });

    let stderr_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut err) = stderr_pipe {
            let _ = err.read_to_end(&mut buf);
        }
        buf
    });

    let timeout = (timeout_secs > 0).then(|| Duration::from_secs(timeout_secs));
    let mut timed_out = false;
    let status = loop {
        match child.try_wait()? {
            Some(status) => break Some(status),
            None => {
                if let Some(limit) = timeout {
                    if start.elapsed() >= limit {
                        timed_out = true;
                        let _ = child.kill();
                        break child.wait().ok();
                    }
                }
                thread::sleep(Duration::from_millis(15));
            }
        }
    };

    let stdout_bytes = stdout_handle.join().unwrap_or_default();
    let stderr_bytes = stderr_handle.join().unwrap_or_default();
    let duration_ms = start.elapsed().as_millis() as u64;

    let stdout = String::from_utf8_lossy(&stdout_bytes).into_owned();
    let mut stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();

    let exit_code = if timed_out {
        if !stderr.is_empty() && !stderr.ends_with('\n') {
            stderr.push('\n');
        }
        stderr.push_str(&format!(
            "Verification command timed out after {timeout_secs}s"
        ));
        124
    } else {
        status.and_then(|s| s.code()).unwrap_or(-1)
    };

    Ok(CommandExecution {
        exit_code,
        stdout,
        stderr,
        duration_ms,
        timed_out,
    })
}

#[cfg(windows)]
fn build_shell_command(command: &str) -> Command {
    use std::os::windows::process::CommandExt;

    let mut cmd = Command::new("cmd");
    // Wrapping in outer quotes follows cmd.exe /C quoting rules so inner quotes,
    // spaces, pipes, and && chains are preserved verbatim.
    cmd.raw_arg(format!("/C \"{command}\""));
    cmd
}

#[cfg(not(windows))]
fn build_shell_command(command: &str) -> Command {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", command]);
    cmd
}
