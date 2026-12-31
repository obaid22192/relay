//! Wave 8: the `rlyd` that `rly up` starts in the background (`KNOWN-LIMITS.md` 1.6, 6.22).

mod common;

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::{git_status_porcelain, rly_bin, run_rly_ok, FixtureOptions, TestRepo};
use rly_core::{daemon_lock_path, daemon_log_path, DaemonLockInfo, ENV_OPERATOR_DIR};
use rly_runtime::is_pid_alive;

/// `rly` with the operator folder of this test. Its output goes to files: a pipe would be held
/// open by the daemon that `rly up` leaves behind.
struct Rly {
    root: PathBuf,
    operator_dir: tempfile::TempDir,
    out_dir: tempfile::TempDir,
}

impl Rly {
    fn command(&self, args: &[&str]) -> Command {
        let out = File::create(self.out_dir.path().join("out.txt")).expect("output file");
        let mut cmd = Command::new(rly_bin());
        cmd.args(args)
            .current_dir(&self.root)
            .env(ENV_OPERATOR_DIR, self.operator_dir.path())
            .stdin(Stdio::null())
            .stdout(out.try_clone().expect("clone"))
            .stderr(out);
        cmd
    }

    fn output(&self) -> String {
        fs::read_to_string(self.out_dir.path().join("out.txt")).unwrap_or_default()
    }

    fn run(&self, args: &[&str]) -> (bool, String) {
        let status = self.command(args).status().expect("run rly");
        (status.success(), self.output())
    }

    fn daemon_pid(&self) -> Option<u32> {
        let raw = fs::read_to_string(daemon_lock_path(&self.root)).ok()?;
        Some(serde_json::from_str::<DaemonLockInfo>(&raw).ok()?.pid)
    }
}

/// Whatever the test finds, the daemon it started does not stay behind.
impl Drop for Rly {
    fn drop(&mut self) {
        let Some(pid) = self.daemon_pid() else {
            return;
        };
        let _ = self.run(&["daemon", "stop"]);
        let deadline = Instant::now() + Duration::from_secs(20);
        while is_pid_alive(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        if is_pid_alive(pid) && !std::thread::panicking() {
            panic!("rlyd {pid} is still running after `rly daemon stop`");
        }
    }
}

#[cfg(unix)]
fn group_of(pid: u32) -> String {
    let out = Command::new("ps")
        .args(["-o", "pgid=", "-p", &pid.to_string()])
        .output()
        .expect("ps");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn log_of(root: &Path) -> String {
    fs::read_to_string(daemon_log_path(root)).unwrap_or_default()
}

#[test]
fn the_daemon_that_rly_up_starts_keeps_a_log_and_outlives_the_terminal() {
    let repo = TestRepo::new_rust_fixture(FixtureOptions::default());
    run_rly_ok(&repo.root, &["init"]);
    let rly = Rly {
        root: repo.root.clone(),
        operator_dir: tempfile::tempdir().expect("operator dir"),
        out_dir: tempfile::tempdir().expect("output dir"),
    };

    let up = ["up", "--team", "relay-wave1", "--dry-run", "--port", "0"];
    let mut cmd = rly.command(&up);
    // As a shell starts a job: `rly up` leads a process group, which the terminal signals.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd.spawn().expect("spawn `rly up`");
    let job = child.id();
    let status = child.wait().expect("wait for `rly up`");
    assert!(status.success(), "rly up: {}", rly.output());
    let pid = rly.daemon_pid().expect("daemon.json");
    assert!(is_pid_alive(pid));

    // 6.22: what the daemon logs is kept, and Git does not see the file.
    let log = log_of(&repo.root);
    assert!(log.contains("rlyd started"), "log: {log:?}");
    assert!(
        !log.contains('\u{1b}'),
        "colour codes in the log (a `rlyd` next to `rly` that is older than this build? \
         `cargo build -p rly-daemon`): {log:?}"
    );
    assert_eq!(git_status_porcelain(&repo.root), "");

    #[cfg(unix)]
    {
        // 1.6: a session of its own, so not in the job that the terminal ends.
        assert_eq!(
            group_of(pid),
            pid.to_string(),
            "rlyd is in the job of `rly up`"
        );
        // What a closing terminal sends to that job. Nobody may be left in it.
        let _ = Command::new("sh")
            .args(["-c", &format!("kill -HUP -- -{job}")])
            .stderr(Stdio::null())
            .status();
        let until = Instant::now() + Duration::from_secs(2);
        while Instant::now() < until {
            assert!(is_pid_alive(pid), "rlyd ended on the terminal's SIGHUP");
            std::thread::sleep(Duration::from_millis(100));
        }
        let (ok, status) = rly.run(&["--json", "daemon", "status"]);
        assert!(ok && !status.contains("\"running\": false"), "{status}");
    }
    #[cfg(not(unix))]
    let _ = job;

    let (ok, text) = rly.run(&["daemon", "stop"]);
    assert!(ok, "rly daemon stop: {text}");
    let deadline = Instant::now() + Duration::from_secs(20);
    while is_pid_alive(pid) {
        assert!(Instant::now() < deadline, "rlyd {pid} did not stop");
        std::thread::sleep(Duration::from_millis(50));
    }
    let log = log_of(&repo.root);
    assert!(log.contains("shutting down rlyd"), "log: {log:?}");
}
