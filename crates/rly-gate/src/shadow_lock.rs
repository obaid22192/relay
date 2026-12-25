//! The lock on `.relay/shadow/` and `refs/relay/shadow/main` that holds across processes.
//!
//! `rlyd` serialises its own gate runs and promotes with a mutex. `rly` without a daemon runs the
//! gate in its own process, so two of them also need a lock the operating system keeps: an
//! exclusive lock on a file. The system releases it when its holder exits, however it exits, so
//! what a dead process left behind blocks nobody. The file itself stays.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rly_core::{relay_dir, Result, RlyError, INDEXES_SUBDIR};

/// In a folder that `<git dir>/info/exclude` already lists, so `git status` never shows it. No
/// index is named like it.
const LOCK_FILE: &str = ".shadow-gate.lock";
const POLL: Duration = Duration::from_millis(100);

/// How long to wait for another process.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LockWait {
    /// Say that Relay is waiting after this long.
    pub(crate) notice: Duration,
    /// Give up after this long.
    pub(crate) limit: Duration,
}

impl LockWait {
    /// A holder runs the verification command once for each queued change, so the limit is a
    /// multiple of the command's own time limit.
    pub(crate) fn for_verification_timeout(timeout_secs: u64) -> Self {
        Self {
            notice: Duration::from_secs(3),
            limit: Duration::from_secs(timeout_secs.saturating_mul(3).max(600)),
        }
    }
}

/// The lock, held until dropped.
#[derive(Debug)]
pub(crate) struct ShadowLock(File);

impl Drop for ShadowLock {
    fn drop(&mut self) {
        // Closing the file releases it too, but Windows may take a while about that.
        let _ = self.0.unlock();
    }
}

pub(crate) fn lock_path(repo_root: &Path) -> PathBuf {
    relay_dir(repo_root).join(INDEXES_SUBDIR).join(LOCK_FILE)
}

/// Take the lock of the repository at `repo_root`, waiting for whoever has it. `None` when
/// `is_cancelled` turned true during the wait.
pub(crate) fn acquire(
    repo_root: &Path,
    wait: LockWait,
    is_cancelled: impl Fn() -> bool,
) -> Result<Option<ShadowLock>> {
    let path = lock_path(repo_root);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)?;

    let started = Instant::now();
    let mut told = false;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(ShadowLock(file))),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(err)) => return Err(err.into()),
        }
        if is_cancelled() {
            return Ok(None);
        }
        let waited = started.elapsed();
        if waited >= wait.limit {
            return Err(RlyError::Runtime(format!(
                "gave up after {}s waiting for another rly process to finish its gate run or \
                 promote (it holds {}); try again when it has finished",
                waited.as_secs(),
                path.display()
            )));
        }
        if !told && waited >= wait.notice {
            told = true;
            // Not `eprintln!`, which panics when stderr is gone.
            let _ = writeln!(
                std::io::stderr(),
                "rly: waiting for another rly process to finish its gate run or promote..."
            );
        }
        std::thread::sleep(POLL);
    }
}

#[cfg(test)]
mod tests {
    use std::process::{Command, Stdio};

    use tempfile::tempdir;

    use super::*;

    const SHORT: LockWait = LockWait {
        notice: Duration::from_millis(50),
        limit: Duration::from_millis(300),
    };
    /// Set for the child process of `the_lock_of_a_killed_process_does_not_block`.
    const HOLDER_REPO: &str = "RLY_TEST_LOCK_HOLDER_REPO";

    #[test]
    fn a_second_handle_waits_and_gives_up_after_the_limit() {
        let repo = tempdir().unwrap();
        let held = acquire(repo.path(), SHORT, || false).unwrap().unwrap();

        let started = Instant::now();
        let err = acquire(repo.path(), SHORT, || false).unwrap_err();
        assert!(started.elapsed() >= SHORT.limit);
        assert!(err.to_string().contains(LOCK_FILE), "{err}");

        drop(held);
        assert!(acquire(repo.path(), SHORT, || false).unwrap().is_some());
        // Another repository has a lock of its own.
        let other = tempdir().unwrap();
        let _here = acquire(repo.path(), SHORT, || false).unwrap();
        assert!(acquire(other.path(), SHORT, || false).unwrap().is_some());
    }

    #[test]
    fn a_waiter_gets_the_lock_when_it_is_released_and_can_be_cancelled() {
        let repo = tempdir().unwrap();
        let held = acquire(repo.path(), SHORT, || false).unwrap().unwrap();
        let long = LockWait {
            notice: Duration::from_millis(50),
            limit: Duration::from_secs(60),
        };

        assert!(acquire(repo.path(), long, || true).unwrap().is_none());

        let root = repo.path().to_path_buf();
        let (waiting, is_waiting) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let lock = acquire(&root, long, || {
                let _ = waiting.send(());
                false
            });
            lock.unwrap().is_some()
        });
        // It asks whether it is cancelled only after it has found the lock taken.
        is_waiting.recv_timeout(Duration::from_secs(30)).unwrap();
        drop(held);
        assert!(waiter.join().unwrap());
    }

    /// Not a test of its own: the process that `the_lock_of_a_killed_process_does_not_block`
    /// starts and kills.
    #[test]
    #[ignore = "run by the_lock_of_a_killed_process_does_not_block"]
    fn holds_the_lock_until_killed() {
        let Some(repo) = std::env::var_os(HOLDER_REPO) else {
            return;
        };
        let repo = PathBuf::from(repo);
        let _held = acquire(&repo, SHORT, || false).unwrap().unwrap();
        fs::write(repo.join("held"), "").unwrap();
        // Ends by itself should the parent die first.
        std::thread::sleep(Duration::from_secs(60));
    }

    #[test]
    fn the_lock_of_a_killed_process_does_not_block() {
        let repo = tempdir().unwrap();
        let mut holder = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "shadow_lock::tests::holds_the_lock_until_killed",
                "--ignored",
            ])
            .env(HOLDER_REPO, repo.path())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();

        let started = Instant::now();
        while !repo.path().join("held").exists() {
            let exited = holder.try_wait().unwrap();
            if exited.is_some() || started.elapsed() > Duration::from_secs(30) {
                let _ = holder.kill();
                panic!("the other process did not take the lock: {exited:?}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let while_alive = acquire(repo.path(), SHORT, || false).map(|lock| lock.is_some());

        holder.kill().unwrap();
        holder.wait().unwrap();
        assert!(while_alive.is_err(), "{while_alive:?}");
        let after = LockWait {
            notice: Duration::from_secs(5),
            limit: Duration::from_secs(30),
        };
        assert!(acquire(repo.path(), after, || false).unwrap().is_some());
        assert!(lock_path(repo.path()).is_file());
    }
}
