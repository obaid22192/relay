use std::collections::BTreeMap;
use std::io::{ErrorKind, Read};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rly_core::{Result, RlyError, ENV_AGENT_TOKEN};

use crate::sandbox::{self, SandboxPlan};

const POLL_INTERVAL: Duration = Duration::from_millis(15);
/// Longest wait for stdout/stderr to close once the process tree has been reaped.
const DRAIN_BUDGET: Duration = Duration::from_secs(1);

/// Result of running a verification command inside `.relay/shadow/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandExecution {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
    pub timed_out: bool,
    pub cancelled: bool,
}

/// [`run_in_sandbox`] with the plan for a folder of which nothing else is known.
#[cfg(test)]
pub fn run_verification_command<F>(
    working_dir: &Path,
    command: &str,
    timeout_secs: u64,
    extra_env: &BTreeMap<String, String>,
    is_cancelled: F,
) -> Result<CommandExecution>
where
    F: Fn() -> bool,
{
    run_in_sandbox(
        working_dir,
        command,
        timeout_secs,
        extra_env,
        &SandboxPlan::for_working_dir(working_dir),
        is_cancelled,
    )
}

/// Run `command` in `working_dir` using `cmd /C` on Windows and `sh -c` on Unix, confined as
/// `plan` says (see [`sandbox`]).
///
///
/// An empty or whitespace-only command succeeds immediately with exit code `0` unless
/// `is_cancelled()` is already `true`.
///
/// The run ends when the shell exits, `timeout_secs` elapses or `is_cancelled()` becomes `true`,
/// and in all three cases the entire spawned process tree (Windows Job Object / Unix process
/// group, and on Linux whatever left the group: see `escaped.rs`) is terminated. **Background
/// processes do not survive the shell:** its exit code is the
/// verdict, so whatever it left running is killed at once rather than waited for. A command that
/// needs background work to finish must wait for it itself.
///
/// A process that left the tree can still hold stdout/stderr open. The output is then drained for
/// at most [`DRAIN_BUDGET`] and whatever was captured is returned. A cancel that cuts this drain
/// short reports the run as cancelled.
pub fn run_in_sandbox<F>(
    working_dir: &Path,
    command: &str,
    timeout_secs: u64,
    extra_env: &BTreeMap<String, String>,
    plan: &SandboxPlan,
    is_cancelled: F,
) -> Result<CommandExecution>
where
    F: Fn() -> bool,
{
    let not_run = || CommandExecution {
        exit_code: 130,
        stdout: String::new(),
        stderr: String::new(),
        duration_ms: 0,
        timed_out: false,
        cancelled: true,
    };
    if is_cancelled() {
        return Ok(not_run());
    }

    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Ok(CommandExecution {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
            duration_ms: 0,
            timed_out: false,
            cancelled: false,
        });
    }

    // Labelling a large folder for the first time takes a while, and looks at the cancel.
    let confinement = match sandbox::prepare(plan, working_dir, extra_env, &is_cancelled) {
        Err(_) if is_cancelled() => return Ok(not_run()),
        prepared => prepared?,
    };
    if is_cancelled() {
        return Ok(not_run());
    }

    let start = Instant::now();
    let mut tree_guard = platform::ProcessTreeGuard::prepare();
    let mut cmd = build_shell_command(trimmed);
    cmd.current_dir(working_dir)
        .env("RLY_WORKSPACE_ID", "shadow")
        .envs(extra_env)
        // The command runs code an agent wrote, and is no agent: whoever started this process
        // may have been one.
        .env_remove(ENV_AGENT_TOKEN)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Last, so that the configuration cannot take it off.
    #[cfg(target_os = "linux")]
    tree_guard.mark(&mut cmd);
    match &confinement {
        Some(confinement) => confinement.configure(&mut cmd, extra_env),
        // On Windows the shell does not run before it is in the job: what it started before
        // that would stay outside, and outlive the run (`KNOWN-LIMITS.md` 3.1).
        None => sandbox::start_suspended(&mut cmd),
    }

    let mut child = cmd.spawn().map_err(|e| {
        RlyError::Verification(format!(
            "failed to spawn verification command `{trimmed}` in `{}`: {e}",
            working_dir.display()
        ))
    })?;
    #[cfg(test)]
    thread::sleep(PAUSE_BEFORE_THE_JOB.with(|pause| pause.get()));
    tree_guard.attach(&child);
    // In the job before it runs: the child has not run anything yet.
    let released = match &confinement {
        Some(confinement) => confinement.release(&child),
        None => sandbox::resume_suspended(&child).map_err(|err| {
            RlyError::Verification(format!(
                "failed to start verification command `{trimmed}`: {err}"
            ))
        }),
    };
    if let Err(err) = released {
        tree_guard.terminate(&mut child);
        return Err(err);
    }

    let readers = [
        OutputReader::spawn(child.stdout.take()),
        OutputReader::spawn(child.stderr.take()),
    ];

    let timeout = (timeout_secs > 0).then(|| Duration::from_secs(timeout_secs));
    let mut timed_out = false;
    let mut cancelled = false;
    let status = loop {
        if is_cancelled() {
            cancelled = true;
            tree_guard.terminate(&mut child);
            break None;
        }
        match child.try_wait()? {
            Some(status) => {
                // Anything the shell left behind would hold the output pipes open.
                tree_guard.terminate(&mut child);
                break Some(status);
            }
            None => {
                if let Some(limit) = timeout {
                    if start.elapsed() >= limit {
                        timed_out = true;
                        tree_guard.terminate(&mut child);
                        break None;
                    }
                }
                thread::sleep(POLL_INTERVAL);
            }
        }
    };

    // Every path out of the loop has terminated the tree.
    let complete = drain(&readers, DRAIN_BUDGET, &is_cancelled);
    cancelled |= !complete && is_cancelled();
    let [stdout_bytes, stderr_bytes] = readers.map(OutputReader::take);
    let duration_ms = start.elapsed().as_millis() as u64;

    let stdout = String::from_utf8_lossy(&stdout_bytes).into_owned();
    let mut stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();

    let exit_code = if cancelled {
        130
    } else if timed_out {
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

    // First, so that it survives the excerpt that goes into the gate event.
    let note = confinement.and_then(|c| c.finish(exit_code, &stdout, &stderr));
    if let Some(note) = note {
        stderr.insert_str(0, &format!("{note}\n"));
    }

    Ok(CommandExecution {
        exit_code,
        stdout,
        stderr,
        duration_ms,
        timed_out,
        cancelled,
    })
}

#[cfg(test)]
thread_local! {
    /// How long a run on this thread waits between starting the shell and putting it into the
    /// job. A test makes the gap wide enough to see what happens in it.
    pub(crate) static PAUSE_BEFORE_THE_JOB: std::cell::Cell<Duration> =
        const { std::cell::Cell::new(Duration::ZERO) };
}

/// Collects one output pipe on its own thread, so that what has arrived so far can be taken
/// even if the pipe never closes.
struct OutputReader {
    captured: Arc<Mutex<Vec<u8>>>,
    abandoned: Arc<AtomicBool>,
    thread: thread::JoinHandle<()>,
}

impl OutputReader {
    fn spawn<R: Read + Send + 'static>(pipe: Option<R>) -> Self {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let abandoned = Arc::new(AtomicBool::new(false));
        let (sink, stop) = (Arc::clone(&captured), Arc::clone(&abandoned));
        let thread = thread::spawn(move || {
            let Some(mut pipe) = pipe else { return };
            let mut chunk = [0u8; 8192];
            while !stop.load(Ordering::Acquire) {
                match pipe.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => sink
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .extend_from_slice(&chunk[..n]),
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        });
        Self {
            captured,
            abandoned,
            thread,
        }
    }

    /// Take the bytes captured so far. A thread still blocked on the pipe is left behind; it
    /// drops the pipe at its next read.
    fn take(self) -> Vec<u8> {
        self.abandoned.store(true, Ordering::Release);
        std::mem::take(&mut *self.captured.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// Wait until every pipe has closed, `budget` elapses or `is_cancelled()`; `true` if all closed.
fn drain(readers: &[OutputReader], budget: Duration, is_cancelled: &impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + budget;
    loop {
        if readers.iter().all(|r| r.thread.is_finished()) {
            return true;
        }
        if is_cancelled() || Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(2));
    }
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

#[cfg(unix)]
fn build_shell_command(command: &str) -> Command {
    use std::os::unix::process::CommandExt;

    let mut cmd = Command::new("sh");
    cmd.args(["-c", command]);
    // Place the shell in its own process group (pgid == child pid) so the whole process tree
    // can be signalled via `killpg`.
    cmd.process_group(0);
    cmd
}

#[cfg(not(any(windows, unix)))]
fn build_shell_command(command: &str) -> Command {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", command]);
    cmd
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::process::{Child, Command, Stdio};
    use std::ptr;
    use std::thread;
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicAccountingInformation,
        JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
        TerminateJobObject, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    const REAP_WAIT_BUDGET: Duration = Duration::from_secs(2);

    pub struct ProcessTreeGuard {
        pid: u32,
        job_handle: HANDLE,
        attached: bool,
    }

    impl ProcessTreeGuard {
        /// Create an anonymous Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` ahead of
        /// `Command::spawn` so attachment is a single Win32 call immediately after spawn.
        pub fn prepare() -> Self {
            // SAFETY: Null security attributes and null name create an anonymous Job Object.
            let job = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
            if job.is_null() || job == INVALID_HANDLE_VALUE {
                return Self {
                    pid: 0,
                    job_handle: ptr::null_mut(),
                    attached: false,
                };
            }

            // SAFETY: Zeroed `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` is valid per Win32 ABI.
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
                // SAFETY: `job` is a valid handle returned by `CreateJobObjectW`.
                unsafe {
                    let _ = CloseHandle(job);
                }
                return Self {
                    pid: 0,
                    job_handle: ptr::null_mut(),
                    attached: false,
                };
            }

            Self {
                pid: 0,
                job_handle: job,
                attached: false,
            }
        }

        pub fn attach(&mut self, child: &Child) {
            self.pid = child.id();
            if self.job_handle.is_null() {
                return;
            }
            let process_handle = child.as_raw_handle() as HANDLE;
            // SAFETY: `self.job_handle` is a live Job Object and `process_handle` is owned by `child`.
            let assigned = unsafe { AssignProcessToJobObject(self.job_handle, process_handle) };
            if assigned != 0 {
                self.attached = true;
            } else {
                // Child already exited or nested job assignment failed; close unused handle so
                // `terminate` falls back to `taskkill /T /F`.
                let handle = self.job_handle;
                self.job_handle = ptr::null_mut();
                // SAFETY: `handle` is a live Job Object owned by `self`.
                unsafe {
                    let _ = CloseHandle(handle);
                }
            }
        }

        pub fn terminate(&mut self, child: &mut Child) {
            if !self.job_handle.is_null() && self.attached {
                let job = self.job_handle;
                // SAFETY: `job` is a valid attached Job Object owned exclusively by `self`.
                unsafe {
                    let _ = TerminateJobObject(job, 1);
                }
                // `TerminateJobObject` initiates asynchronous termination; wait briefly until
                // the kernel finishes tearing down all processes in the job.
                let deadline = Instant::now() + REAP_WAIT_BUDGET;
                while Instant::now() < deadline {
                    // SAFETY: Zeroed `JOBOBJECT_BASIC_ACCOUNTING_INFORMATION` is valid output storage.
                    let mut acct: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION =
                        unsafe { std::mem::zeroed() };
                    let ok = unsafe {
                        QueryInformationJobObject(
                            job,
                            JobObjectBasicAccountingInformation,
                            (&raw mut acct).cast::<c_void>(),
                            std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                            ptr::null_mut(),
                        )
                    };
                    if ok == 0 || acct.ActiveProcesses == 0 {
                        break;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                self.job_handle = ptr::null_mut();
                self.attached = false;
                // SAFETY: `job` is still valid and closed exactly once here.
                unsafe {
                    let _ = CloseHandle(job);
                }
            } else if self.pid != 0 {
                // Fallback when Job Object attachment was unavailable.
                let _ = Command::new("taskkill")
                    .args(["/PID", &self.pid.to_string(), "/T", "/F"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }

            let _ = child.kill();
            let _ = child.wait();
        }

        pub fn disarm(&mut self) {
            if !self.job_handle.is_null() {
                let handle = self.job_handle;
                self.job_handle = ptr::null_mut();
                self.attached = false;
                // SAFETY: `handle` is a valid Job Object closed exactly once.
                unsafe {
                    let _ = CloseHandle(handle);
                }
            }
        }
    }

    impl Drop for ProcessTreeGuard {
        fn drop(&mut self) {
            self.disarm();
        }
    }
}

#[cfg(unix)]
mod platform {
    use std::process::Child;
    use std::thread;
    use std::time::{Duration, Instant};

    pub struct ProcessTreeGuard {
        pgid: Option<libc::pid_t>,
        disarmed: bool,
        /// For what leaves the group. macOS and other Unix have no way to find it: a process
        /// that calls `setsid` there outlives the run (`KNOWN-LIMITS.md` 3.1).
        #[cfg(target_os = "linux")]
        mark: crate::escaped::Mark,
    }

    impl ProcessTreeGuard {
        pub fn prepare() -> Self {
            Self {
                pgid: None,
                disarmed: false,
                #[cfg(target_os = "linux")]
                mark: crate::escaped::Mark::new(),
            }
        }

        /// Give the command what [`Self::terminate`] finds it by.
        #[cfg(target_os = "linux")]
        pub fn mark(&self, cmd: &mut std::process::Command) {
            self.mark.set(cmd);
        }

        pub fn attach(&mut self, child: &Child) {
            self.pgid = libc::pid_t::try_from(child.id()).ok().filter(|&p| p > 0);
        }

        pub fn terminate(&mut self, child: &mut Child) {
            self.disarmed = true;
            if let Some(pgid) = self.pgid {
                // SAFETY: `pgid` is the positive process group id created by `process_group(0)`.
                unsafe {
                    let _ = libc::killpg(pgid, libc::SIGTERM);
                }
                let deadline = Instant::now() + Duration::from_millis(100);
                while Instant::now() < deadline {
                    if matches!(child.try_wait(), Ok(Some(_))) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                // Escalate to SIGKILL for the entire group so no descendant survives.
                // SAFETY: `pgid` is the child's process group id; ESRCH is harmless.
                unsafe {
                    let _ = libc::killpg(pgid, libc::SIGKILL);
                }
            }
            let _ = child.kill();
            let _ = child.wait();
            #[cfg(target_os = "linux")]
            self.mark.kill_survivors(self.pgid);
        }
    }

    impl Drop for ProcessTreeGuard {
        fn drop(&mut self) {
            if !self.disarmed {
                if let Some(pgid) = self.pgid {
                    // Best-effort reap if the runner exits early (e.g., on panic or IO error).
                    // SAFETY: `pgid` is the child's process group id; ESRCH is harmless.
                    unsafe {
                        let _ = libc::killpg(pgid, libc::SIGKILL);
                    }
                    #[cfg(target_os = "linux")]
                    self.mark.kill_survivors(self.pgid);
                }
            }
        }
    }
}

#[cfg(not(any(windows, unix)))]
mod platform {
    use std::process::Child;

    pub struct ProcessTreeGuard;

    impl ProcessTreeGuard {
        pub fn prepare() -> Self {
            Self
        }
        pub fn attach(&mut self, _child: &Child) {}
        pub fn terminate(&mut self, child: &mut Child) {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::mpsc;

    /// Yields `partial` once, then blocks like a pipe whose writer never closes it.
    struct StuckPipe {
        sent: bool,
        writer: mpsc::Receiver<()>,
    }

    impl Read for StuckPipe {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if !self.sent {
                self.sent = true;
                buf[..7].copy_from_slice(b"partial");
                return Ok(7);
            }
            let _ = self.writer.recv();
            Ok(0)
        }
    }

    fn stuck_reader() -> (mpsc::Sender<()>, OutputReader) {
        let (hold, writer) = mpsc::channel();
        let reader = OutputReader::spawn(Some(StuckPipe {
            sent: false,
            writer,
        }));
        while reader.captured.lock().unwrap().is_empty() {
            thread::sleep(Duration::from_millis(1));
        }
        (hold, reader)
    }

    /// Set for the process that `the_verification_command_gets_no_agent_token` starts.
    const PROBE_DIR: &str = "RLY_TEST_TOKEN_PROBE_DIR";

    /// Not a test of its own: a process with an agent token in its environment.
    #[test]
    #[ignore = "run by the_verification_command_gets_no_agent_token"]
    fn verifies_with_an_inherited_token() {
        let Some(dir) = std::env::var_os(PROBE_DIR) else {
            return;
        };
        let command = if cfg!(windows) { "set" } else { "env" };
        // The configuration cannot hand one over either.
        let extra = BTreeMap::from([(ENV_AGENT_TOKEN.to_string(), "from-config".to_string())]);
        let run = run_verification_command(Path::new(&dir), command, 30, &extra, || false).unwrap();
        assert_eq!(run.exit_code, 0, "{}", run.stderr);
        assert!(run.stdout.contains(PROBE_DIR), "{}", run.stdout);
        assert!(!run.stdout.contains(ENV_AGENT_TOKEN), "{}", run.stdout);
    }

    #[test]
    fn the_verification_command_gets_no_agent_token() {
        let dir = tempfile::tempdir().unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "runner::tests::verifies_with_an_inherited_token",
                "--ignored",
            ])
            .env(PROBE_DIR, dir.path())
            .env(ENV_AGENT_TOKEN, "token-of-an-agent")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{text}");
        assert!(text.contains("1 passed"), "the probe did not run: {text}");
    }

    #[test]
    fn drain_gives_up_on_a_pipe_that_never_closes_and_keeps_its_output() {
        let (_hold, reader) = stuck_reader();
        let readers = [reader];
        let start = Instant::now();

        assert!(!drain(&readers, Duration::from_millis(100), &|| false));

        assert!(start.elapsed() >= Duration::from_millis(100));
        assert!(start.elapsed() < Duration::from_secs(5));
        let [reader] = readers;
        assert_eq!(reader.take(), b"partial");
    }

    #[test]
    fn drain_stops_at_once_on_cancel() {
        let (_hold, reader) = stuck_reader();
        let start = Instant::now();

        assert!(!drain(&[reader], Duration::from_secs(60), &|| true));

        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
