//! Linux: what left the verifier's process group (`setsid`, a daemon that forks twice) is found
//! by a variable that every process of a run inherits (`KNOWN-LIMITS.md` 3.1).
//!
//! This guards against accidents and is not a sandbox. Not found: a process started with a
//! cleared environment (`env -i`), one that writes over its own (some servers do, to set their
//! title), and one whose environment may not be read (`sudo`, a process that made itself
//! undumpable, such as `ssh-agent`). macOS and other Unix have no `/proc/<pid>/environ`: there
//! a process that leaves the group still outlives the run.

use std::collections::BTreeSet;
use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::process::Command;
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};

const PREFIX: &str = "RLY_GATE_RUN_";
/// How long the processes of a run are hunted before the run ends without them.
const BUDGET: Duration = Duration::from_secs(2);
/// Between `SIGTERM` and `SIGKILL`, as the process group gets.
const GRACE: Duration = Duration::from_millis(100);
const POLL: Duration = Duration::from_millis(10);

/// The variable of one run. Its name is of this run alone, so that a run inside a run (a
/// verification command that runs a gate) keeps the outer run's beside its own.
pub(crate) struct Mark {
    /// `NAME=1`, as it stands in an environment.
    entry: String,
}

impl Mark {
    pub(crate) fn new() -> Self {
        Self {
            entry: format!("{PREFIX}{}=1", rly_core::new_ulid()),
        }
    }

    pub(crate) fn set(&self, cmd: &mut Command) {
        if let Some((name, value)) = self.entry.split_once('=') {
            cmd.env(name, value);
        }
    }

    /// Kill every process that carries the mark, until none is left or [`BUDGET`] is over. Says
    /// so in one line when some of them were outside `group`, which `killpg` had not reached.
    pub(crate) fn kill_survivors(&self, group: Option<libc::pid_t>) {
        let deadline = Instant::now() + BUDGET;
        let mut outside = BTreeSet::new();
        let mut left = self.look();
        while !left.is_empty() && Instant::now() < deadline {
            for survivor in &left {
                // SAFETY: a query; a process that is gone gives -1.
                let its_group = unsafe { libc::getpgid(survivor.pid) };
                if its_group > 0 && Some(its_group) != group {
                    outside.insert(survivor.pid);
                }
                survivor.signal(libc::SIGTERM, &self.entry);
            }
            let grace = Instant::now() + GRACE;
            while Instant::now() < grace && left.iter().any(|s| carries(s.pid, &self.entry)) {
                thread::sleep(POLL);
            }
            for survivor in &left {
                survivor.signal(libc::SIGKILL, &self.entry);
            }
            thread::sleep(POLL);
            // What one of them started meanwhile has the mark too.
            left = self.look();
        }
        if !left.is_empty() {
            let pids: Vec<String> = left.iter().map(|s| s.pid.to_string()).collect();
            eprintln!(
                "rly: could not end what the verification command left running (pid {})",
                pids.join(", ")
            );
        } else if !outside.is_empty() {
            eprintln!(
                "rly: killed {} process(es) that the verification command left outside its \
                 process group",
                outside.len()
            );
        }
    }

    /// [`Self::survivors`], asked again when there are none: a process in the middle of `execve`
    /// shows an empty environment for an instant.
    fn look(&self) -> Vec<Survivor> {
        let found = self.survivors();
        if !found.is_empty() {
            return found;
        }
        thread::sleep(POLL);
        self.survivors()
    }

    /// The live processes that carry the mark. Those of other users are not readable, unless
    /// this process is root's, and then the mark still picks only those of this run.
    fn survivors(&self) -> Vec<Survivor> {
        let Ok(processes) = fs::read_dir("/proc") else {
            return Vec::new();
        };
        let me = std::process::id();
        processes
            .filter_map(|entry| {
                entry
                    .ok()?
                    .file_name()
                    .to_str()?
                    .parse::<libc::pid_t>()
                    .ok()
            })
            .filter(|&pid| u32::try_from(pid).is_ok_and(|pid| pid != me))
            .filter(|&pid| carries(pid, &self.entry))
            .filter_map(|pid| Survivor::hold(pid, &self.entry))
            .collect()
    }
}

/// `false` for a process that ended meanwhile: its environment cannot be read, or, for one not
/// yet waited for, is empty.
fn carries(pid: libc::pid_t, entry: &str) -> bool {
    fs::read(format!("/proc/{pid}/environ")).is_ok_and(|environment| {
        environment
            .split(|&byte| byte == 0)
            .any(|found| found == entry.as_bytes())
    })
}

struct Survivor {
    pid: libc::pid_t,
    /// Names this very process, also once its pid is another's. `None` before Linux 5.3.
    pidfd: Option<OwnedFd>,
}

impl Survivor {
    /// Take hold of `pid`, which carried `entry` a moment ago. `None` if it no longer does.
    fn hold(pid: libc::pid_t, entry: &str) -> Option<Self> {
        // SAFETY: the call takes a pid and flags, and gives a new descriptor or -1.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        let pidfd = RawFd::try_from(fd)
            .ok()
            .filter(|&fd| fd >= 0)
            // SAFETY: a descriptor just opened, which nothing else owns.
            .map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
        // Read again: the descriptor is of whatever has the pid now.
        carries(pid, entry).then_some(Self { pid, pidfd })
    }

    /// A signal that does not reach a process that took the pid over.
    fn signal(&self, signal: libc::c_int, entry: &str) {
        match &self.pidfd {
            // SAFETY: an open pidfd, no siginfo and no flags. A process that ended gives ESRCH.
            Some(pidfd) => unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    pidfd.as_raw_fd(),
                    signal,
                    ptr::null::<libc::siginfo_t>(),
                    0,
                );
            },
            None => {
                if carries(self.pid, entry) {
                    // SAFETY: a positive pid; a process that ended gives ESRCH.
                    unsafe {
                        libc::kill(self.pid, signal);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::process::Child;

    use super::*;
    use crate::runner::run_verification_command;

    /// Writes its pid to the file named and stays.
    const DAEMON: &str = "echo $$ > \"$1.new\" && mv \"$1.new\" \"$1\"\nexec sleep 300\n";

    fn scene() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("daemon.sh"), DAEMON).unwrap();
        dir
    }

    /// Shell: wait until each of `names` has written its pid, which it does outside the group.
    fn started(names: &str) -> String {
        format!("for f in {names}; do while [ ! -f $f ]; do sleep 0.02; done; done")
    }

    fn pid_in(dir: &Path, name: &str) -> libc::pid_t {
        let text = fs::read_to_string(dir.join(name)).unwrap();
        text.trim().parse().unwrap()
    }

    /// Neither gone nor waiting to be waited for.
    fn running(pid: libc::pid_t) -> bool {
        fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
            stat.rsplit_once(')')
                .is_some_and(|(_, rest)| !rest.trim_start().starts_with('Z'))
        })
    }

    fn assert_gone(dir: &Path, name: &str) {
        let pid = pid_in(dir, name);
        let deadline = Instant::now() + Duration::from_secs(5);
        while running(pid) {
            assert!(Instant::now() < deadline, "`{name}` (pid {pid}) still runs");
            thread::sleep(POLL);
        }
    }

    /// A `sleep` of the test's own, with the mark of another run. Ends with the test.
    struct Bystander(Child);

    impl Bystander {
        fn new(mark: &Mark) -> Self {
            let mut cmd = Command::new("sleep");
            cmd.arg("300");
            mark.set(&mut cmd);
            let this = Self(cmd.spawn().unwrap());
            // `spawn` returns while `execve` may still be setting the environment up.
            let deadline = Instant::now() + Duration::from_secs(5);
            while !carries(this.pid(), &mark.entry) {
                assert!(Instant::now() < deadline, "no environment");
                thread::sleep(POLL);
            }
            this
        }

        fn pid(&self) -> libc::pid_t {
            libc::pid_t::try_from(self.0.id()).unwrap()
        }

        fn is_running(&mut self) -> bool {
            self.0.try_wait().unwrap().is_none()
        }
    }

    impl Drop for Bystander {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn run(
        dir: &Path,
        command: &str,
        timeout_secs: u64,
        is_cancelled: impl Fn() -> bool,
    ) -> crate::runner::CommandExecution {
        run_verification_command(dir, command, timeout_secs, &BTreeMap::new(), is_cancelled)
            .unwrap()
    }

    /// `KNOWN-LIMITS.md` 3.1: `killpg` reaches the process group and nothing that left it.
    #[test]
    fn what_left_the_process_group_ends_with_the_run() {
        let dir = scene();
        let mut other = Bystander::new(&Mark::new());
        let command = format!(
            "setsid sh daemon.sh plain & \
             (setsid sh daemon.sh orphan &); \
             nohup setsid sh daemon.sh silent >/dev/null 2>&1 & \
             env RLY_GATE_RUN_INNER=1 setsid sh daemon.sh nested & \
             {}; echo done",
            started("plain orphan silent nested")
        );

        let result = run(dir.path(), &command, 60, || false);

        assert_eq!(result.exit_code, 0, "{}", result.stderr);
        assert_eq!(result.stdout, "done\n");
        for name in ["plain", "orphan", "silent", "nested"] {
            assert_gone(dir.path(), name);
        }
        assert!(other.is_running(), "killed a process of another run");
    }

    #[test]
    fn a_run_that_times_out_or_is_cancelled_leaves_nothing_behind() {
        let dir = scene();
        let mut other = Bystander::new(&Mark::new());

        let command = format!("setsid sh daemon.sh late & {}; sleep 60", started("late"));
        let result = run(dir.path(), &command, 2, || false);
        assert!(result.timed_out, "{result:?}");
        assert_gone(dir.path(), "late");

        let command = format!(
            "setsid sh daemon.sh stopped & {}; sleep 60",
            started("stopped")
        );
        let result = run(dir.path(), &command, 60, || {
            dir.path().join("stopped").is_file()
        });
        assert!(result.cancelled, "{result:?}");
        assert_gone(dir.path(), "stopped");

        assert!(other.is_running(), "killed a process of another run");
    }

    /// Before Linux 5.3 there is no pidfd: the mark is read again right before the signal.
    #[test]
    fn without_a_pidfd_the_mark_is_checked_before_the_signal() {
        let mark = Mark::new();
        let mut marked = Bystander::new(&mark);
        let mut other = Bystander::new(&Mark::new());

        for pid in [other.pid(), marked.pid()] {
            Survivor { pid, pidfd: None }.signal(libc::SIGKILL, &mark.entry);
        }

        assert!(!marked.0.wait().unwrap().success());
        assert!(other.is_running());
    }
}
