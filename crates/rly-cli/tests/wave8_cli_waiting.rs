//! Wave 8: a command whose request takes `rlyd` a while says what it waits for, on stderr. The
//! daemon here is a stand-in that is slow on purpose.

mod common;

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::thread;
use std::time::Duration;

use common::{run_rly_with_stdin_and_env, CmdOutput, FixtureOptions, TestRepo};
use rly_core::{
    daemon_lock_path, ApprovalKind, DaemonLockInfo, PendingApproval, ENV_AGENT_TOKEN,
    ROUTE_APPROVALS, ROUTE_HEALTH,
};
use serde_json::json;

/// Longer than a command stays silent.
const SLOW: Duration = Duration::from_secs(5);

/// Answer the health check and the list of approvals at once, and everything else with a refusal
/// after `delay`.
fn serve(listener: TcpListener, delay: Duration) {
    for socket in listener.incoming().flatten() {
        thread::spawn(move || answer(socket, delay));
    }
}

fn answer(mut socket: TcpStream, delay: Duration) {
    let mut request = Vec::new();
    let mut piece = [0u8; 4096];
    while !request.windows(4).any(|end| end == b"\r\n\r\n") {
        match socket.read(&mut piece) {
            Ok(0) | Err(_) => return,
            Ok(count) => request.extend_from_slice(&piece[..count]),
        }
    }
    let request = String::from_utf8_lossy(&request).into_owned();
    let (status, body) = if request.starts_with(&format!("GET {ROUTE_HEALTH} ")) {
        let health = json!({ "status": "ok", "pid": std::process::id(), "version": "0",
                             "started_at_ms": 1 });
        ("200 OK", health)
    } else if request.starts_with(&format!("GET {ROUTE_APPROVALS} ")) {
        let approval = PendingApproval {
            id: "01JAPPROVAL".to_string(),
            kind: ApprovalKind::ContextHandoff,
            agent_id: "worker-1".to_string(),
            reason: "full context".to_string(),
            requested_compute: None,
            trigger: None,
            created_at_ms: 1,
            resolved: false,
            approved: None,
        };
        ("200 OK", json!([approval]))
    } else {
        thread::sleep(delay);
        (
            "409 Conflict",
            json!({ "error": "the daemon's own answer" }),
        )
    };
    let body = body.to_string();
    let _ = write!(
        socket,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
}

/// The two lock files of a daemon at `port`.
fn write_locks(root: &Path, operator_file: &Path, port: u16) {
    let lock = DaemonLockInfo {
        pid: std::process::id(),
        host: "127.0.0.1".to_string(),
        port,
        token: "shared".to_string(),
        repo_root: root.to_path_buf(),
        started_at_ms: 1,
        version: "0".to_string(),
        operator_lock: Some(operator_file.to_path_buf()),
    };
    let path = daemon_lock_path(root);
    fs::create_dir_all(path.parent().expect("folder")).expect(".relay");
    for path in [path.as_path(), operator_file] {
        fs::write(path, serde_json::to_string(&lock).expect("lock")).expect("write lock");
    }
}

fn run_against(delay: Duration, args: &[&str]) -> CmdOutput {
    let repo = TestRepo::new_rust_fixture(FixtureOptions::default());
    let outside = tempfile::tempdir().expect("folder");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("address").port();
    write_locks(&repo.root, &outside.path().join("operator.json"), port);
    thread::spawn(move || serve(listener, delay));
    let out = run_rly_with_stdin_and_env(&repo.root, args, "", &[(ENV_AGENT_TOKEN, "")]);
    assert!(!out.status.success(), "{}", out.stdout);
    assert!(
        out.stderr.contains("the daemon's own answer"),
        "{}",
        out.stderr
    );
    assert_eq!(out.stdout, "", "stdout is for the result");
    out
}

const COMPUTE: [&str; 6] = ["compute", "worker-1", "--cli", "claude", "--model", "haiku"];

#[test]
fn a_slow_request_says_what_it_waits_for() {
    let cases: [(&[&str], &str); 3] = [
        (&["handoff", "worker-1"], "hand off worker-1"),
        (&COMPUTE, "switch worker-1 to claude/haiku"),
        (
            &["approvals", "approve", "01JAPP"],
            "carry out what approval 01JAPPROVAL asks for",
        ),
    ];
    thread::scope(|scope| {
        for (args, what) in cases {
            scope.spawn(move || {
                let said = run_against(SLOW, args).stderr;
                let line = format!("waiting for rlyd to {what} ");
                assert_eq!(said.matches(&line).count(), 1, "{args:?}: {said}");
            });
        }
    });
}

#[test]
fn a_quick_answer_comes_without_it() {
    let said = run_against(Duration::ZERO, &COMPUTE).stderr;
    assert!(!said.contains("waiting for rlyd"), "{said}");
}
