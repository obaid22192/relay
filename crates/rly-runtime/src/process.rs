#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
use windows as platform;

use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};

use rly_core::{CommandSpec, Result, RlyError, ENV_AGENT_TOKEN};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};

/// Make `cmd` start a process that outlives the terminal of this one: on Unix it gets a session
/// of its own, so closing the terminal or ending the shell's job sends it no `SIGHUP`. For a
/// background `rlyd`, which treats `SIGHUP` as a request to stop.
pub fn detach_from_terminal(cmd: &mut Command) {
    platform::detach_from_terminal(cmd);
}

/// Cross-platform OS handle ensuring all spawned descendant processes are terminated together
/// (Windows Job Objects with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`; Unix process groups).
#[derive(Debug)]
pub struct ProcessTreeGuard {
    inner: platform::PlatformGuard,
}

impl ProcessTreeGuard {
    /// Attach a `ProcessTreeGuard` to an already spawned `std::process::Child`.
    pub fn attach_child(child: &Child) -> Result<Self> {
        Ok(Self {
            inner: platform::PlatformGuard::attach_child(child)?,
        })
    }

    pub fn pid(&self) -> u32 {
        self.inner.pid()
    }

    pub fn terminate(&mut self) -> Result<()> {
        self.inner.terminate()
    }
}

/// Async writer handle wrapping a spawned child's piped stdin.
#[derive(Debug)]
pub struct ChildStdinWriter {
    file: tokio::fs::File,
}

impl ChildStdinWriter {
    pub fn from_child_stdin(stdin: ChildStdin) -> Self {
        let std_file = std_file_from_stdin(stdin);
        Self {
            file: tokio::fs::File::from_std(std_file),
        }
    }

    /// Write raw bytes to child stdin and flush the write buffer.
    pub async fn write_all(&mut self, bytes: &[u8]) -> Result<()> {
        self.file.write_all(bytes).await?;
        self.file.flush().await?;
        Ok(())
    }

    /// Write a single line (appending `\n` if not already present) to child stdin.
    pub async fn write_line(&mut self, line: &str) -> Result<()> {
        if line.ends_with('\n') {
            self.write_all(line.as_bytes()).await
        } else {
            let mut buf = Vec::with_capacity(line.len() + 1);
            buf.extend_from_slice(line.as_bytes());
            buf.push(b'\n');
            self.write_all(&buf).await
        }
    }
}

/// Async line reader over a spawned child's piped stdout or stderr.
pub type ChildLineReader = Lines<BufReader<tokio::fs::File>>;

/// Running child process owned by a `ProcessTreeGuard` with piped stdin/stdout/stderr.
#[derive(Debug)]
pub struct ManagedChild {
    guard: ProcessTreeGuard,
    child: Child,
}

impl ManagedChild {
    pub fn spawn(spec: &CommandSpec) -> Result<Self> {
        if spec.program.trim().is_empty() {
            return Err(RlyError::Runtime(
                "cannot spawn ManagedChild with empty program".to_string(),
            ));
        }

        let program = platform::resolve_program(&spec.program);
        let prepared_args = platform::prepare_args(&program, &spec.args);
        let mut cmd = Command::new(&program);
        cmd.args(&prepared_args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        if !spec.cwd.as_os_str().is_empty() {
            cmd.current_dir(&spec.cwd);
        }
        // A daemon started from an agent's shell has that agent's token: not for its children.
        cmd.env_remove(ENV_AGENT_TOKEN);
        for (k, v) in &spec.env {
            cmd.env(k, v);
        }

        #[cfg(unix)]
        platform::PlatformGuard::configure_command(&mut cmd);

        let mut child = cmd.spawn().map_err(|err| {
            RlyError::Runtime(format!(
                "failed to spawn `{}` (resolved `{}`): {err}",
                spec.program,
                program.display()
            ))
        })?;

        let guard = match ProcessTreeGuard::attach_child(&child) {
            Ok(guard) => guard,
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(err);
            }
        };

        Ok(Self { guard, child })
    }

    pub fn pid(&self) -> u32 {
        self.guard.pid()
    }

    pub fn is_alive(&self) -> bool {
        is_pid_alive(self.pid())
    }

    pub fn take_std_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    pub fn take_std_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    pub fn take_std_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
    }

    /// Take an async stdin writer for the child process.
    pub fn take_stdin(&mut self) -> Option<ChildStdinWriter> {
        self.child
            .stdin
            .take()
            .map(ChildStdinWriter::from_child_stdin)
    }

    /// Take an async line reader over the child's stdout.
    pub fn take_stdout_reader(&mut self) -> Option<ChildLineReader> {
        self.child.stdout.take().map(|stdout| {
            let file = tokio::fs::File::from_std(std_file_from_stdout(stdout));
            BufReader::new(file).lines()
        })
    }

    /// Take an async line reader over the child's stderr.
    pub fn take_stderr_reader(&mut self) -> Option<ChildLineReader> {
        self.child.stderr.take().map(|stderr| {
            let file = tokio::fs::File::from_std(std_file_from_stderr(stderr));
            BufReader::new(file).lines()
        })
    }

    pub fn try_wait(&mut self) -> Result<Option<ExitStatus>> {
        Ok(self.child.try_wait()?)
    }

    pub fn wait_blocking(&mut self) -> Result<ExitStatus> {
        Ok(self.child.wait()?)
    }

    /// Terminate the child and every descendant process in its OS job / process group.
    pub fn terminate(&mut self) -> Result<()> {
        let guard_res = self.guard.terminate();
        let _ = self.child.kill();
        let _ = self.child.wait();
        guard_res
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        let _ = self.terminate();
    }
}

/// Check whether an OS process with the given PID is currently alive.
pub fn is_pid_alive(pid: u32) -> bool {
    platform::is_pid_alive(pid)
}

#[cfg(windows)]
fn std_file_from_stdin(stdin: ChildStdin) -> std::fs::File {
    use std::os::windows::io::OwnedHandle;
    std::fs::File::from(OwnedHandle::from(stdin))
}

#[cfg(windows)]
fn std_file_from_stdout(stdout: ChildStdout) -> std::fs::File {
    use std::os::windows::io::OwnedHandle;
    std::fs::File::from(OwnedHandle::from(stdout))
}

#[cfg(windows)]
fn std_file_from_stderr(stderr: ChildStderr) -> std::fs::File {
    use std::os::windows::io::OwnedHandle;
    std::fs::File::from(OwnedHandle::from(stderr))
}

#[cfg(unix)]
fn std_file_from_stdin(stdin: ChildStdin) -> std::fs::File {
    use std::os::unix::io::OwnedFd;
    std::fs::File::from(OwnedFd::from(stdin))
}

#[cfg(unix)]
fn std_file_from_stdout(stdout: ChildStdout) -> std::fs::File {
    use std::os::unix::io::OwnedFd;
    std::fs::File::from(OwnedFd::from(stdout))
}

#[cfg(unix)]
fn std_file_from_stderr(stderr: ChildStderr) -> std::fs::File {
    use std::os::unix::io::OwnedFd;
    std::fs::File::from(OwnedFd::from(stderr))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::time::{Duration, Instant};

    /// Set for the process that `no_child_inherits_an_agent_token` starts.
    const PROBE_DIR: &str = "RLY_TEST_TOKEN_PROBE_DIR";

    /// Not a test of its own: a process that has an agent token in its environment, as a daemon
    /// started from an agent's shell has, and starts children of both kinds.
    #[test]
    #[ignore = "run by no_child_inherits_an_agent_token"]
    fn starts_children_with_an_inherited_token() {
        let Some(dir) = std::env::var_os(PROBE_DIR) else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        for own in [None, Some("own-token-7")] {
            for kind in ["pipes", "pty"] {
                let name = format!("{kind}-{}", own.unwrap_or("none"));
                let dump = format!("env > {name}.tmp && mv {name}.tmp {name}");
                #[cfg(windows)]
                let dump = dump.replace("env >", "set >").replace("&& mv", "&& ren");
                let (program, flag) = if cfg!(windows) {
                    ("cmd.exe", "/C")
                } else {
                    ("/bin/sh", "-c")
                };
                let spec = CommandSpec {
                    program: program.to_string(),
                    args: vec![flag.to_string(), dump],
                    cwd: dir.clone(),
                    env: own
                        .map(|token| (ENV_AGENT_TOKEN.to_string(), token.to_string()))
                        .into_iter()
                        .collect(),
                };
                // Kept alive until the file is there: dropping either one kills the child.
                let wait = || {
                    let started = Instant::now();
                    while !dir.join(&name).exists() {
                        assert!(started.elapsed() < Duration::from_secs(30), "{name}");
                        std::thread::sleep(Duration::from_millis(20));
                    }
                };
                if kind == "pipes" {
                    let _child = ManagedChild::spawn(&spec).unwrap();
                    wait();
                } else {
                    let _session = crate::PtySession::spawn(&spec, 80, 24).unwrap();
                    wait();
                }
            }
        }
    }

    #[test]
    fn no_child_inherits_an_agent_token() {
        let dir = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "process::tests::starts_children_with_an_inherited_token",
                "--ignored",
            ])
            .env(PROBE_DIR, dir.path())
            .env(ENV_AGENT_TOKEN, "token-of-another-agent")
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());

        for kind in ["pipes", "pty"] {
            let env = |own: &str| {
                let text = std::fs::read(dir.path().join(format!("{kind}-{own}"))).unwrap();
                let text = String::from_utf8_lossy(&text).into_owned();
                // The environment was inherited, all but the token.
                assert!(text.contains(PROBE_DIR), "{kind}: {text}");
                assert!(!text.contains("token-of-another-agent"), "{kind}: {text}");
                text
            };
            assert!(!env("none").contains(ENV_AGENT_TOKEN), "{kind}");
            assert!(
                env("own-token-7").contains(&format!("{ENV_AGENT_TOKEN}=own-token-7")),
                "{kind}"
            );
        }
    }

    #[test]
    fn is_pid_alive_reports_current_process_and_rejects_zero() {
        assert!(!is_pid_alive(0));
        assert!(is_pid_alive(std::process::id()));
    }

    #[tokio::test]
    async fn managed_child_pipes_stdin_and_reads_stdout_lines() {
        #[cfg(windows)]
        let spec = CommandSpec {
            program: "powershell.exe".to_string(),
            args: vec![
                "-NoProfile".to_string(),
                "-Command".to_string(),
                "$line = [Console]::In.ReadLine(); [Console]::Out.WriteLine(\"ECHO:$line\")"
                    .to_string(),
            ],
            cwd: std::env::temp_dir(),
            env: BTreeMap::new(),
        };

        #[cfg(unix)]
        let spec = CommandSpec {
            program: "/bin/sh".to_string(),
            args: vec![
                "-c".to_string(),
                "read line; echo \"ECHO:$line\"".to_string(),
            ],
            cwd: std::env::temp_dir(),
            env: BTreeMap::new(),
        };

        let mut child = ManagedChild::spawn(&spec).expect("spawn child");
        let mut stdin = child.take_stdin().expect("piped stdin");
        let mut stdout = child.take_stdout_reader().expect("piped stdout");

        stdin.write_line("hello-relay").await.expect("write stdin");
        drop(stdin);

        let line = tokio::time::timeout(Duration::from_secs(10), stdout.next_line())
            .await
            .expect("stdout timed out")
            .expect("stdout io ok")
            .expect("received echo line");
        assert_eq!(line.trim(), "ECHO:hello-relay");

        let status = child.wait_blocking().expect("wait child");
        assert!(status.success());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_job_object_reaps_parent_and_grandchild_processes() {
        let script = r#"
$grandchild = Start-Process -FilePath "powershell.exe" -ArgumentList @("-NoProfile", "-Command", "Start-Sleep -Seconds 60") -WindowStyle Hidden -PassThru
[Console]::Out.WriteLine("GRANDCHILD_PID=$($grandchild.Id)")
[Console]::Out.Flush()
Start-Sleep -Seconds 60
"#;
        let spec = CommandSpec {
            program: "powershell.exe".to_string(),
            args: vec![
                "-NoProfile".to_string(),
                "-Command".to_string(),
                script.to_string(),
            ],
            cwd: std::env::temp_dir(),
            env: BTreeMap::new(),
        };

        let mut child = ManagedChild::spawn(&spec).expect("spawn parent inside Job Object");
        let parent_pid = child.pid();
        assert!(is_pid_alive(parent_pid), "parent process should be alive");

        let mut stdout = child.take_stdout_reader().expect("stdout reader");
        let mut grandchild_pid: Option<u32> = None;
        let read_deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < read_deadline {
            let remaining = read_deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, stdout.next_line()).await {
                Ok(Ok(Some(line))) => {
                    if let Some(rest) = line.trim().strip_prefix("GRANDCHILD_PID=") {
                        if let Ok(parsed) = rest.trim().parse::<u32>() {
                            grandchild_pid = Some(parsed);
                            break;
                        }
                    }
                }
                _ => break,
            }
        }

        let gc_pid = grandchild_pid.expect("parent should have reported grandchild PID");
        assert!(
            is_pid_alive(gc_pid),
            "grandchild PID {gc_pid} should be alive before Job Object termination"
        );

        // Terminate via ManagedChild -> ProcessTreeGuard -> TerminateJobObject + CloseHandle.
        child.terminate().expect("terminate job object");

        let reap_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < reap_deadline {
            if !is_pid_alive(parent_pid) && !is_pid_alive(gc_pid) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        assert!(
            !is_pid_alive(parent_pid),
            "parent PID {parent_pid} should be dead after Job Object termination"
        );
        assert!(
            !is_pid_alive(gc_pid),
            "grandchild PID {gc_pid} should be reaped by Windows Job Object"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_process_group_reaps_parent_and_grandchild_processes() {
        let spec = CommandSpec {
            program: "/bin/sh".to_string(),
            args: vec![
                "-c".to_string(),
                "sleep 60 & echo GRANDCHILD_PID=$!; sleep 60".to_string(),
            ],
            cwd: std::env::temp_dir(),
            env: BTreeMap::new(),
        };

        let mut child = ManagedChild::spawn(&spec).expect("spawn parent in process group");
        let parent_pid = child.pid();
        let mut stdout = child.take_stdout_reader().expect("stdout reader");
        let line = tokio::time::timeout(Duration::from_secs(5), stdout.next_line())
            .await
            .expect("timeout")
            .expect("io")
            .expect("line");
        let gc_pid: u32 = line
            .trim()
            .strip_prefix("GRANDCHILD_PID=")
            .expect("prefix")
            .parse()
            .expect("pid");

        assert!(is_pid_alive(parent_pid));
        assert!(is_pid_alive(gc_pid));

        child.terminate().expect("terminate process group");

        let reap_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < reap_deadline {
            if !is_pid_alive(parent_pid) && !is_pid_alive(gc_pid) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        assert!(!is_pid_alive(parent_pid));
        assert!(!is_pid_alive(gc_pid));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_process_group_kills_descendants_that_outlive_a_reaped_leader() {
        // An ignored SIGTERM is inherited, so only SIGKILL ends the `sleep`.
        let spec = CommandSpec {
            program: "/bin/sh".to_string(),
            args: vec![
                "-c".to_string(),
                "trap '' TERM; sleep 60 & echo GRANDCHILD_PID=$!".to_string(),
            ],
            cwd: std::env::temp_dir(),
            env: BTreeMap::new(),
        };

        let mut child = ManagedChild::spawn(&spec).expect("spawn leader");
        let mut stdout = child.take_stdout_reader().expect("stdout reader");
        let line = tokio::time::timeout(Duration::from_secs(5), stdout.next_line())
            .await
            .expect("timeout")
            .expect("io")
            .expect("line");
        let gc_pid: u32 = line
            .trim()
            .strip_prefix("GRANDCHILD_PID=")
            .expect("prefix")
            .parse()
            .expect("pid");
        child.wait_blocking().expect("reap leader");
        assert!(is_pid_alive(gc_pid));

        child.terminate().expect("terminate process group");

        let reap_deadline = Instant::now() + Duration::from_secs(5);
        while is_pid_alive(gc_pid) && Instant::now() < reap_deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!is_pid_alive(gc_pid));
    }
}
