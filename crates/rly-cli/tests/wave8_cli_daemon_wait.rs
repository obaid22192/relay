//! Wave 8: `rly daemon stop` returns when the daemon has closed its database, and `rly up` waits
//! for one that is closing. An `rlyd` removes `daemon.json` when it has done so; here this test
//! program is the process that `daemon.json` names, and takes its time.

mod common;

use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use common::{rly_bin, run_rly_ok, FixtureOptions, TestRepo};
use rly_core::{
    daemon_lock_path, daemon_log_path, DaemonLockInfo, ENV_AGENT_TOKEN, ENV_OPERATOR_DIR,
    ROUTE_HEALTH, ROUTE_SHUTDOWN,
};
use serde_json::json;
use tempfile::TempDir;

/// Longer than the 3 s in which `rly daemon stop` stays silent.
const CLOSING: Duration = Duration::from_secs(5);
/// Longer than the 5 s that any command gives a daemon that does not answer.
const CLOSING_LONG: Duration = Duration::from_secs(8);

struct Bench {
    repo: TestRepo,
    outside: TempDir,
}

struct Ended {
    ok: bool,
    stdout: String,
    stderr: String,
    /// Whether `daemon.json` of this test was still there when the command returned.
    still_closing: bool,
}

impl Bench {
    fn new() -> Self {
        let repo = TestRepo::new_rust_fixture(FixtureOptions::default());
        run_rly_ok(&repo.root, &["init"]);
        Self {
            repo,
            outside: tempfile::tempdir().expect("folder"),
        }
    }

    fn lock_path(&self) -> PathBuf {
        daemon_lock_path(&self.repo.root)
    }

    /// The output goes to files: a pipe would be held open by the daemon `rly up` leaves behind.
    fn run(&self, args: &[&str]) -> Ended {
        let file = |name: &str| self.outside.path().join(name);
        let create = |name: &str| File::create(file(name)).expect("output file");
        let status = Command::new(rly_bin())
            .args(args)
            .current_dir(&self.repo.root)
            .env(ENV_OPERATOR_DIR, file("operator"))
            .env(ENV_AGENT_TOKEN, "")
            .stdin(Stdio::null())
            .stdout(create("out.txt"))
            .stderr(create("err.txt"))
            .status()
            .expect("run rly");
        let read = |name: &str| fs::read_to_string(file(name)).expect("output");
        Ended {
            ok: status.success(),
            stdout: read("out.txt"),
            stderr: read("err.txt"),
            still_closing: names_this_process(&self.lock_path()),
        }
    }

    /// The two lock files of a daemon at `port`, which is this process.
    fn write_locks(&self, port: u16) {
        let operator_file = self.outside.path().join("operator.json");
        let lock = DaemonLockInfo {
            pid: std::process::id(),
            host: "127.0.0.1".to_string(),
            port,
            token: "shared".to_string(),
            repo_root: self.repo.root.clone(),
            started_at_ms: 1,
            version: "0".to_string(),
            operator_lock: Some(operator_file.clone()),
        };
        for path in [&self.lock_path(), &operator_file] {
            fs::write(path, serde_json::to_string(&lock).expect("lock")).expect("write lock");
        }
    }
}

fn names_this_process(lock_path: &Path) -> bool {
    let raw = fs::read_to_string(lock_path).unwrap_or_default();
    serde_json::from_str::<DaemonLockInfo>(&raw).is_ok_and(|lock| lock.pid == std::process::id())
}

/// Accept a shutdown, and remove `lock_path` only `closing` later.
fn serve(listener: TcpListener, lock_path: PathBuf, closing: Duration) {
    for mut socket in listener.incoming().flatten() {
        let request = head_of(&mut socket);
        if request.starts_with(&format!("POST {ROUTE_SHUTDOWN} ")) {
            answer(&mut socket, &json!({ "ok": true }).to_string());
            thread::sleep(closing);
            fs::remove_file(&lock_path).expect("remove daemon.json");
            return;
        }
        assert!(
            request.starts_with(&format!("GET {ROUTE_HEALTH} ")),
            "{request}"
        );
        let health = json!({ "status": "ok", "pid": std::process::id(), "version": "0",
                             "started_at_ms": 1 });
        answer(&mut socket, &health.to_string());
    }
}

fn head_of(socket: &mut TcpStream) -> String {
    let mut request = Vec::new();
    let mut piece = [0u8; 4096];
    while !request.windows(4).any(|end| end == b"\r\n\r\n") {
        match socket.read(&mut piece) {
            Ok(0) | Err(_) => break,
            Ok(count) => request.extend_from_slice(&piece[..count]),
        }
    }
    String::from_utf8_lossy(&request).into_owned()
}

fn answer(socket: &mut TcpStream, body: &str) {
    let _ = write!(
        socket,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
}

/// `rly daemon stop` against a daemon that takes `closing` to close.
fn stop(closing: Duration) -> Ended {
    let bench = Bench::new();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    bench.write_locks(listener.local_addr().expect("address").port());
    let lock_path = bench.lock_path();
    let daemon = thread::spawn(move || serve(listener, lock_path, closing));
    let ended = bench.run(&["daemon", "stop"]);
    daemon.join().expect("stand-in daemon");
    assert!(ended.ok, "{}", ended.stderr);
    assert!(ended.stdout.contains("Stopped"), "{}", ended.stdout);
    ended
}

#[test]
fn a_stop_returns_when_the_database_is_closed_and_says_what_it_waits_for() {
    let ended = stop(CLOSING);
    assert!(!ended.still_closing, "it returned before the daemon closed");
    let said = ended.stderr;
    let line = format!("waiting for rlyd (pid {}) to end", std::process::id());
    assert_eq!(said.matches(&line).count(), 1, "{said}");
    assert!(said.contains(".relay/rlyd.log"), "{said}");
}

#[test]
fn a_quick_stop_says_nothing_more() {
    let said = stop(Duration::ZERO).stderr;
    assert!(!said.contains("waiting"), "{said}");
}

#[test]
fn rly_up_waits_for_a_daemon_that_is_closing() {
    let bench = Bench::new();
    // It has stopped to listen, so nobody has this port.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("address").port();
    drop(listener);
    bench.write_locks(port);
    let lock_path = bench.lock_path();
    let begun = Instant::now();
    let closing = thread::spawn(move || {
        thread::sleep(CLOSING_LONG);
        assert!(names_this_process(&lock_path), "another daemon took over");
        fs::remove_file(&lock_path).expect("remove daemon.json");
    });
    let up = bench.run(&["up", "--team", "relay-wave1", "--dry-run", "--port", "0"]);
    let took = begun.elapsed();
    closing.join().expect("the closing daemon");
    // First of all: whatever was started does not stay behind.
    let stopped = bench
        .lock_path()
        .exists()
        .then(|| bench.run(&["daemon", "stop"]));

    assert!(up.ok, "{}", up.stderr);
    assert!(took >= CLOSING_LONG, "{took:?}");
    let line = format!("before this one (pid {})", std::process::id());
    assert!(up.stderr.contains(&line), "{}", up.stderr);
    let stopped = stopped.expect("`rly up` leaves a daemon");
    assert!(stopped.ok, "{}", stopped.stderr);
    assert!(!bench.lock_path().exists());
}

#[test]
fn rly_up_says_that_the_daemon_ended_when_it_cannot_serve() {
    let bench = Bench::new();
    let taken = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = taken.local_addr().expect("address").port().to_string();
    let up = bench.run(&["up", "--team", "relay-wave1", "--dry-run", "--port", &port]);
    assert!(!up.ok, "{}", up.stdout);
    for part in ["ended before it could serve", "rlyd.log"] {
        assert!(up.stderr.contains(part), "no {part:?} in: {}", up.stderr);
    }
    let log = fs::read_to_string(daemon_log_path(&bench.repo.root)).expect("log");
    assert!(log.contains(&port), "{log}");
    assert!(!bench.lock_path().exists());
}
