#![allow(dead_code)]

pub mod agent;
pub mod daemon;
pub mod exe;
pub mod operator;
pub mod promote;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

// Not every test binary starts a daemon.
#[allow(unused_imports)]
pub use operator::{operator_lock, start_daemon};

use rly_core::{
    relay_db_path, GitConfig, RelayConfig, SqliteStateStore, StateNode, StateStore,
    VerificationConfig, WorkspaceConfig, WorkspaceRecord,
};
use serde_json::Value;
use tempfile::TempDir;

#[derive(Debug, Clone)]
pub struct CmdOutput {
    pub status: ExitStatus,
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// The `rly` under test. `RLY_TEST_BIN` points repeated runs at a copy, so that they do not keep
/// the one in `target/` locked while others build.
pub fn rly_bin() -> PathBuf {
    let Some(copy) = std::env::var_os("RLY_TEST_BIN") else {
        return PathBuf::from(env!("CARGO_BIN_EXE_rly"));
    };
    // Written to the handle itself, which the test harness does not capture: a run against an old
    // binary has to be visible even when every test passes.
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| {
        use std::io::Write as _;
        let _ = writeln!(
            std::io::stderr(),
            "note: testing RLY_TEST_BIN={}, not the `rly` built with these tests",
            Path::new(&copy).display()
        );
    });
    PathBuf::from(copy)
}

pub fn run_rly(repo_root: &Path, args: &[&str]) -> CmdOutput {
    let output = Command::new(rly_bin())
        .args(args)
        .current_dir(repo_root)
        .output()
        .unwrap_or_else(|e| panic!("failed to execute rly {:?}: {e}", args));
    CmdOutput {
        status: output.status,
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

pub fn run_rly_ok(repo_root: &Path, args: &[&str]) -> CmdOutput {
    let out = run_rly(repo_root, args);
    assert!(
        out.status.success(),
        "rly {:?} failed (code={:?}) in {}\n--- stdout ---\n{}\n--- stderr ---\n{}",
        args,
        out.code,
        repo_root.display(),
        out.stdout,
        out.stderr
    );
    out
}

pub fn run_rly_json(repo_root: &Path, args: &[&str]) -> Value {
    let out = run_rly_ok(repo_root, args);
    serde_json::from_str(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "failed to parse JSON from `rly {:?}`: {e}\n--- stdout ---\n{}\n--- stderr ---\n{}",
            args, out.stdout, out.stderr
        )
    })
}

pub fn run_git(repo_root: &Path, args: &[&str]) -> CmdOutput {
    let output = Command::new("git")
        .args(["-c", "core.longpaths=true"])
        .args(args)
        .current_dir(repo_root)
        .output()
        .unwrap_or_else(|e| panic!("failed to execute git {:?}: {e}", args));
    CmdOutput {
        status: output.status,
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

pub fn run_git_ok(repo_root: &Path, args: &[&str]) -> String {
    let out = run_git(repo_root, args);
    assert!(
        out.status.success(),
        "git {:?} failed (code={:?}) in {}\n--- stdout ---\n{}\n--- stderr ---\n{}",
        args,
        out.code,
        repo_root.display(),
        out.stdout,
        out.stderr
    );
    out.stdout
}

pub fn git_status_porcelain(repo_root: &Path) -> String {
    run_git_ok(repo_root, &["status", "--porcelain"])
}

pub fn git_branches(repo_root: &Path) -> Vec<String> {
    let out = run_git_ok(repo_root, &["branch", "--format=%(refname:short)"]);
    out.lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

pub fn git_log_oneline(repo_root: &Path) -> Vec<String> {
    let out = run_git_ok(repo_root, &["log", "--oneline"]);
    out.lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

pub fn git_head_commit_message(repo_root: &Path) -> String {
    run_git_ok(repo_root, &["log", "-1", "--format=%B"])
}

pub fn git_tree_sha_of_ref(repo_root: &Path, git_ref: &str) -> String {
    let spec = format!("{git_ref}^{{tree}}");
    run_git_ok(repo_root, &["rev-parse", &spec])
        .trim()
        .to_string()
}

/// Convert a path to an extended-length (`\\?\`) path on Windows when approaching `MAX_PATH`,
/// so standard library `fs` calls in tests can read/write >260-char paths cleanly.
pub fn win_long_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let s = path.as_os_str().to_string_lossy();
        if !s.starts_with(r"\\?\") && s.len() >= 240 {
            return PathBuf::from(format!(r"\\?\{}", s.replace('/', "\\")));
        }
    }
    path.to_path_buf()
}

pub fn write_file_utf8(path: &Path, content: &str) {
    let target = win_long_path(path);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .unwrap_or_else(|e| panic!("failed to create parent dir {}: {e}", parent.display()));
    }
    fs::write(&target, content)
        .unwrap_or_else(|e| panic!("failed to write {}: {e}", target.display()));
}

pub fn read_file_utf8(path: &Path) -> String {
    let target = win_long_path(path);
    fs::read_to_string(&target)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", target.display()))
}

pub fn default_rust_fixture_config(verification_cmd: &str) -> RelayConfig {
    RelayConfig {
        verification: VerificationConfig {
            command: verification_cmd.to_string(),
            timeout_secs: 120,
            max_parallel_verifiers: 1,
            sandbox: Default::default(),
        },
        workspace: WorkspaceConfig::default(),
        git: GitConfig::default(),
        ..Default::default()
    }
}

pub struct FixtureOptions {
    pub config: Option<RelayConfig>,
    pub extra_gitignore: Vec<String>,
    pub ignore_relay_toml: bool,
    pub include_wave1_team: bool,
}

impl Default for FixtureOptions {
    fn default() -> Self {
        Self {
            config: Some(default_rust_fixture_config("cargo check")),
            extra_gitignore: Vec::new(),
            ignore_relay_toml: false,
            include_wave1_team: true,
        }
    }
}

pub struct TestRepo {
    pub dir: TempDir,
    pub root: PathBuf,
}

impl TestRepo {
    pub fn new_rust_fixture(opts: FixtureOptions) -> Self {
        let dir = tempfile::tempdir().expect("create tempdir");
        let root = dir.path().to_path_buf();

        run_git_ok(&root, &["init"]);
        run_git_ok(&root, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        run_git_ok(&root, &["config", "user.name", "Relay QA"]);
        run_git_ok(&root, &["config", "user.email", "qa@relay.local"]);
        run_git_ok(&root, &["config", "core.longpaths", "true"]);
        run_git_ok(&root, &["config", "core.autocrlf", "false"]);

        let mut gitignore_lines = vec![
            "/target/".to_string(),
            "**/*.rs.bk".to_string(),
            ".relay/workspaces/".to_string(),
            ".relay/shadow/".to_string(),
            ".relay/indexes/".to_string(),
            ".relay/relay.db".to_string(),
            ".relay/relay.db-wal".to_string(),
            ".relay/relay.db-shm".to_string(),
            ".relay/daemon.json".to_string(),
            "!.relay/teams/".to_string(),
            "!.relay/teams/*.toml".to_string(),
        ];
        if opts.ignore_relay_toml {
            gitignore_lines.push("relay.toml".to_string());
        }
        gitignore_lines.extend(opts.extra_gitignore);
        write_file_utf8(
            &root.join(".gitignore"),
            &(gitignore_lines.join("\n") + "\n"),
        );

        write_file_utf8(
            &root.join("Cargo.toml"),
            r#"[package]
name = "relay_fixture"
version = "0.1.0"
edition = "2021"
"#,
        );

        write_file_utf8(
            &root.join("src/auth.rs"),
            r#"pub fn verify_token(user_id: &str, token: &str) -> bool {
    !user_id.is_empty() && token.starts_with("tok_")
}
"#,
        );

        write_file_utf8(
            &root.join("src/checkout.rs"),
            r#"use crate::auth::verify_token;

pub fn process_checkout(
    user_id: &str,
    token: &str,
    amount_cents: u64,
) -> Result<u64, &'static str> {
    if !verify_token(user_id, token) {
        return Err("unauthorized");
    }
    Ok(amount_cents)
}
"#,
        );

        write_file_utf8(
            &root.join("src/lib.rs"),
            r#"pub mod auth;
pub mod checkout;

pub fn health_check() -> bool {
    checkout::process_checkout("u1", "tok_ok", 100).is_ok()
}
"#,
        );

        if let Some(ref cfg) = opts.config {
            let toml_str = toml::to_string_pretty(cfg).expect("serialize RelayConfig");
            write_file_utf8(&root.join("relay.toml"), &toml_str);
        }

        if opts.include_wave1_team {
            write_file_utf8(
                &root.join(".relay/teams/relay-wave1.toml"),
                r#"[team]
name = "Relay Wave 1 Squad"
description = "Wave 1 E2E test squad"
mode = "autonomous"

[[agents]]
name = "worker-auth"
role = "worker"
cli = "claude"
default_model = "sonnet"
default_effort = "medium"

[[agents]]
name = "worker-billing"
role = "worker"
cli = "agy"
default_model = "gemini-4-neon-high"
default_effort = "high"
"#,
            );
        }

        run_git_ok(&root, &["add", "-A"]);
        run_git_ok(&root, &["commit", "-m", "chore: initial fixture repo"]);

        Self { dir, root }
    }
}

pub fn resolve_workspace_record(repo_root: &Path, ws_name: &str) -> Option<WorkspaceRecord> {
    let out = run_rly(repo_root, &["ws", "list", "--json"]);
    if out.status.success() {
        if let Ok(val) = serde_json::from_str::<Value>(&out.stdout) {
            let list_val = if val.is_array() {
                Some(val)
            } else {
                val.get("workspaces").cloned()
            };
            if let Some(arr) = list_val {
                if let Ok(records) = serde_json::from_value::<Vec<WorkspaceRecord>>(arr) {
                    if let Some(found) = records
                        .into_iter()
                        .find(|r| r.name == ws_name || r.id == ws_name)
                    {
                        return Some(found);
                    }
                }
            }
        }
    }

    if let Ok(store) = SqliteStateStore::open(&relay_db_path(repo_root)) {
        if let Ok(Some(rec)) = store.get_workspace(ws_name) {
            return Some(rec);
        }
    }
    None
}

pub fn resolve_workspace_path(repo_root: &Path, ws_name: &str) -> PathBuf {
    if let Some(rec) = resolve_workspace_record(repo_root, ws_name) {
        if rec.path.is_absolute() {
            return rec.path;
        }
        return repo_root.join(rec.path);
    }
    repo_root.join(".relay").join("workspaces").join(ws_name)
}

pub fn parse_log_nodes(val: &Value) -> Vec<StateNode> {
    let arr = if val.is_array() {
        val.clone()
    } else if let Some(n) = val.get("nodes") {
        n.clone()
    } else if let Some(n) = val.get("state_nodes") {
        n.clone()
    } else {
        panic!("unexpected `rly log --json` shape: {val}");
    };
    serde_json::from_value(arr)
        .unwrap_or_else(|e| panic!("failed to deserialize StateNode list: {e}\n{val}"))
}

pub fn list_state_nodes(repo_root: &Path) -> Vec<StateNode> {
    let val = run_rly_json(repo_root, &["log", "--json"]);
    parse_log_nodes(&val)
}

pub fn latest_state_for_workspace(repo_root: &Path, ws_name: &str) -> StateNode {
    let ws_id = resolve_workspace_record(repo_root, ws_name)
        .map(|r| r.id)
        .unwrap_or_else(|| ws_name.to_string());
    let nodes = list_state_nodes(repo_root);
    nodes
        .into_iter()
        .filter(|n| n.workspace_id == ws_id || n.workspace_id == ws_name)
        .max_by(|a, b| (a.timestamp_ms, &a.id).cmp(&(b.timestamp_ms, &b.id)))
        .unwrap_or_else(|| panic!("no StateNode found for workspace `{ws_name}` (id={ws_id})"))
}

pub fn checkpoint_and_get_state(
    repo_root: &Path,
    ws_name: &str,
    summary: &str,
    ready: bool,
    agent: Option<&str>,
    cli: Option<&str>,
) -> StateNode {
    let before_ids: std::collections::HashSet<String> = list_state_nodes(repo_root)
        .into_iter()
        .map(|n| n.id)
        .collect();

    let mut args = vec!["checkpoint", ws_name, "-m", summary];
    if ready {
        args.push("--ready");
    }
    if let Some(a) = agent {
        args.push("--agent");
        args.push(a);
    }
    if let Some(c) = cli {
        args.push("--cli");
        args.push(c);
    }
    run_rly_ok(repo_root, &args);

    let ws_id = resolve_workspace_record(repo_root, ws_name)
        .map(|r| r.id)
        .unwrap_or_else(|| ws_name.to_string());
    let after_nodes = list_state_nodes(repo_root);
    after_nodes
        .into_iter()
        .filter(|n| {
            !before_ids.contains(&n.id) && (n.workspace_id == ws_id || n.workspace_id == ws_name)
        })
        .max_by(|a, b| (a.timestamp_ms, &a.id).cmp(&(b.timestamp_ms, &b.id)))
        .unwrap_or_else(|| latest_state_for_workspace(repo_root, ws_name))
}

pub fn extract_ws_env_vars(val: &Value) -> (String, String) {
    if let Some(vars) = val.get("vars") {
        let ws_id = vars
            .get("RLY_WORKSPACE_ID")
            .and_then(|v| v.as_str())
            .or_else(|| val.get("workspace_id").and_then(|v| v.as_str()))
            .unwrap_or_else(|| panic!("missing RLY_WORKSPACE_ID in `ws env --json`: {val}"))
            .to_string();
        let port = vars
            .get("RLY_PORT_OFFSET")
            .and_then(|v| v.as_str().map(str::to_string))
            .or_else(|| {
                val.get("port_offset")
                    .and_then(|v| v.as_u64())
                    .map(|n| n.to_string())
            })
            .unwrap_or_else(|| panic!("missing RLY_PORT_OFFSET in `ws env --json`: {val}"));
        return (ws_id, port);
    }

    let ws_id = val
        .get("RLY_WORKSPACE_ID")
        .or_else(|| val.get("workspace_id"))
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| panic!("missing RLY_WORKSPACE_ID in `ws env --json`: {val}"))
        .to_string();
    let port = val
        .get("RLY_PORT_OFFSET")
        .and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .or_else(|| v.as_u64().map(|n| n.to_string()))
        })
        .or_else(|| {
            val.get("port_offset")
                .and_then(|v| v.as_u64())
                .map(|n| n.to_string())
        })
        .unwrap_or_else(|| panic!("missing RLY_PORT_OFFSET in `ws env --json`: {val}"));

    (ws_id, port)
}

/// Fast cross-platform Rust verification command that runs `rustc` directly (~150ms)
/// and emits real compiler diagnostics (e.g. `error[E0061]`) without Cargo lock contention.
pub fn fast_rust_verify_cmd() -> &'static str {
    "rustc --crate-type lib --edition 2021 --emit=metadata -o .relay_check.rmeta src/lib.rs"
}

/// Let a verification command write into `dir`, a folder of a test outside the repository. On
/// Windows the gate runs the command at low integrity, which writes only where a folder is
/// labelled for it.
pub fn open_to_the_gate(dir: &Path) {
    if cfg!(windows) {
        let done = Command::new("icacls")
            .arg(dir)
            .args(["/setintegritylevel", "(OI)(CI)L"])
            .output()
            .expect("run icacls");
        assert!(done.status.success(), "icacls {}: {done:?}", dir.display());
    }
}

pub fn run_rly_with_stdin_and_env(
    repo_root: &Path,
    args: &[&str],
    stdin_data: &str,
    envs: &[(&str, &str)],
) -> CmdOutput {
    use std::io::Write;
    use std::process::Stdio;

    let mut cmd = Command::new(rly_bin());
    cmd.args(args)
        .current_dir(repo_root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd
        .spawn()
        .unwrap_or_else(|e| panic!("failed to spawn rly {:?}: {e}", args));
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(stdin_data.as_bytes());
    }
    let output = child
        .wait_with_output()
        .unwrap_or_else(|e| panic!("failed to wait on rly {:?}: {e}", args));
    CmdOutput {
        status: output.status,
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

impl TestRepo {
    /// TypeScript fixture where `src/checkout.ts` imports `UserSession` and `createSession`
    /// from `src/auth/session.ts`, plus `src/unrelated.ts`.
    pub fn new_ts_auth_checkout_fixture(config: RelayConfig) -> Self {
        let dir = tempfile::tempdir().expect("create tempdir");
        let root = dir.path().to_path_buf();

        run_git_ok(&root, &["init"]);
        run_git_ok(&root, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        run_git_ok(&root, &["config", "user.name", "Relay QA"]);
        run_git_ok(&root, &["config", "user.email", "qa@relay.local"]);
        run_git_ok(&root, &["config", "core.longpaths", "true"]);
        run_git_ok(&root, &["config", "core.autocrlf", "false"]);

        write_file_utf8(
            &root.join(".gitignore"),
            concat!(
                "node_modules/\n",
                ".relay/workspaces/\n",
                ".relay/shadow/\n",
                ".relay/indexes/\n",
                ".relay/runtime/\n",
                ".relay/relay.db\n",
                ".relay/relay.db-wal\n",
                ".relay/relay.db-shm\n",
                ".relay/daemon.json\n",
                "!.relay/teams/\n",
                "!.relay/teams/*.toml\n",
            ),
        );

        write_file_utf8(
            &root.join("src/auth/session.ts"),
            r#"export interface UserSession {
  userId: string;
  token: string;
}

export function createSession(userId: string, token: string): UserSession {
  return { userId, token };
}
"#,
        );

        write_file_utf8(
            &root.join("src/checkout.ts"),
            r#"import { UserSession, createSession } from "./auth/session";

export function runCheckout(session: UserSession): boolean {
  return Boolean(session.userId && session.token);
}

export function guestCheckout(): UserSession {
  return createSession("guest", "tok_guest");
}
"#,
        );

        write_file_utf8(
            &root.join("src/unrelated.ts"),
            r#"export const APP_VERSION = "1.0.0";
"#,
        );

        let toml_str = toml::to_string_pretty(&config).expect("serialize RelayConfig");
        write_file_utf8(&root.join("relay.toml"), &toml_str);

        run_git_ok(&root, &["add", "-A"]);
        run_git_ok(
            &root,
            &["commit", "-m", "chore: initial ts session fixture"],
        );

        Self { dir, root }
    }

    /// Rust fixture where `src/checkout.rs` imports `UserSession` and `verify_session` from
    /// `src/auth/session.rs` (`crate::auth::session`), plus `src/unrelated.rs`.
    /// Compiles cleanly with `fast_rust_verify_cmd()`.
    pub fn new_rust_session_fixture(config: RelayConfig) -> Self {
        let dir = tempfile::tempdir().expect("create tempdir");
        let root = dir.path().to_path_buf();

        run_git_ok(&root, &["init"]);
        run_git_ok(&root, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        run_git_ok(&root, &["config", "user.name", "Relay QA"]);
        run_git_ok(&root, &["config", "user.email", "qa@relay.local"]);
        run_git_ok(&root, &["config", "core.longpaths", "true"]);
        run_git_ok(&root, &["config", "core.autocrlf", "false"]);

        write_file_utf8(
            &root.join(".gitignore"),
            concat!(
                "/target/\n",
                ".relay_check.rmeta\n",
                "*.rmeta\n",
                ".relay/workspaces/\n",
                ".relay/shadow/\n",
                ".relay/indexes/\n",
                ".relay/runtime/\n",
                ".relay/relay.db\n",
                ".relay/relay.db-wal\n",
                ".relay/relay.db-shm\n",
                ".relay/daemon.json\n",
                "!.relay/teams/\n",
                "!.relay/teams/*.toml\n",
            ),
        );

        write_file_utf8(
            &root.join("Cargo.toml"),
            r#"[package]
name = "relay_session_fixture"
version = "0.1.0"
edition = "2021"
"#,
        );

        write_file_utf8(&root.join("src/auth/mod.rs"), "pub mod session;\n");

        write_file_utf8(
            &root.join("src/auth/session.rs"),
            r#"pub struct UserSession {
    pub user_id: String,
    pub token: String,
}

pub fn verify_session(session: &UserSession) -> bool {
    !session.user_id.is_empty() && session.token.starts_with("tok_")
}
"#,
        );

        write_file_utf8(
            &root.join("src/checkout.rs"),
            r#"use crate::auth::session::{verify_session, UserSession};

pub fn process_checkout(session: &UserSession, amount_cents: u64) -> Result<u64, &'static str> {
    if !verify_session(session) {
        return Err("unauthorized");
    }
    Ok(amount_cents)
}
"#,
        );

        write_file_utf8(
            &root.join("src/unrelated.rs"),
            r#"pub const VERSION: &str = "0.1.0";
"#,
        );

        write_file_utf8(
            &root.join("src/lib.rs"),
            r#"pub mod auth;
pub mod checkout;
pub mod unrelated;

pub fn health_check() -> bool {
    let session = auth::session::UserSession {
        user_id: "u1".to_string(),
        token: "tok_ok".to_string(),
    };
    checkout::process_checkout(&session, 100).is_ok()
}
"#,
        );

        let toml_str = toml::to_string_pretty(&config).expect("serialize RelayConfig");
        write_file_utf8(&root.join("relay.toml"), &toml_str);

        run_git_ok(&root, &["add", "-A"]);
        run_git_ok(
            &root,
            &["commit", "-m", "chore: initial rust session fixture"],
        );

        Self { dir, root }
    }
}

/// Controls when a mock stream-json CLI emits `result` (`TurnComplete`) after reading a stdin
/// user turn.
#[derive(Debug, Clone)]
pub enum MockTurnMode {
    /// Emit `result` (`TurnComplete`) immediately after every stdin turn.
    Immediate,
    /// Emit an assistant/step_update ack without emitting `TurnComplete`, modeling an agent that
    /// stays mid-turn while explicitly invoking checkpoint tools.
    HoldOpen,
    /// For self-heal turns (`SHADOW GATE FAILURE:`), wait until the given path exists on disk
    /// before emitting `result` (`TurnComplete`); other turns complete immediately.
    WaitForFile(PathBuf),
}

/// One model call inside a simulated multi-call agent turn (used by Wave 4 telemetry mocks).
#[derive(Debug, Clone)]
pub struct MockModelCall {
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: f64,
    /// Tool name to emit for intermediate calls (None -> assistant text).
    pub tool_name: Option<String>,
}

/// One scripted user turn for [`create_scripted_usage_mock_cli`].
#[derive(Debug, Clone)]
pub struct MockUsageTurn {
    /// Sequence of model calls made within this single turn (each resending context).
    pub calls: Vec<MockModelCall>,
    /// Context window reported by the CLI (`None` or `Some(0)` -> CLI reports no window).
    pub context_window: Option<u64>,
    /// Optional gate file: after emitting all mid-turn calls, wait until this file exists
    /// before emitting the closing `result` (`TurnComplete`) line.
    pub hold_before_result_file: Option<PathBuf>,
    /// Optional gate file: wait until this file exists before emitting the *final* call and
    /// closing `result` (useful for testing mid-turn telemetry before the turn ends).
    pub hold_after_first_call_file: Option<PathBuf>,
}

/// Running totals of one mock CLI process. Both CLIs report some counters for the whole session:
/// `agy` its token usage, Claude `total_cost_usd` and `modelUsage`.
#[derive(Debug, Clone, Default)]
pub struct MockSessionTotals {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cost_usd: f64,
}

/// Render per-call + closing NDJSON lines for one Claude or `agy` turn.
pub fn render_mock_turn_ndjson(
    cli: &str,
    session_id: &str,
    model: &str,
    turn_idx: usize,
    turn: &MockUsageTurn,
    session: &mut MockSessionTotals,
) -> (Vec<String>, Vec<String>, String) {
    let is_agy = cli.eq_ignore_ascii_case("agy") || cli.eq_ignore_ascii_case("antigravity");
    let mut before_hold = Vec::new();
    let mut after_hold = Vec::new();

    let mut sum_in = 0u64;
    let mut sum_out = 0u64;
    let mut sum_cr = 0u64;
    let mut sum_cw = 0u64;
    let mut sum_cost = 0.0f64;

    for (call_idx, call) in turn.calls.iter().enumerate() {
        sum_in = sum_in.saturating_add(call.input_tokens);
        sum_out = sum_out.saturating_add(call.output_tokens);
        sum_cr = sum_cr.saturating_add(call.cache_read_tokens);
        sum_cw = sum_cw.saturating_add(call.cache_write_tokens);
        sum_cost += call.cost_usd;

        let target = if turn.hold_after_first_call_file.is_some() && call_idx > 0 {
            &mut after_hold
        } else {
            &mut before_hold
        };

        if is_agy {
            let step_index = (turn_idx * 10 + call_idx * 2 + 1) as u64;
            target.push(
                serde_json::json!({
                    "event": "step_update",
                    "step_update": {
                        "conversation_id": session_id,
                        "step_type": "agent_response",
                        "step_index": step_index,
                        "state": "DONE",
                        "text_delta": format!("turn {turn_idx} call {call_idx} ok"),
                        "usage": {
                            "input_tokens": call.input_tokens,
                            "output_tokens": call.output_tokens,
                            "cache_read_tokens": call.cache_read_tokens,
                            "cache_write_tokens": call.cache_write_tokens
                        }
                    }
                })
                .to_string(),
            );
            if let Some(tool) = &call.tool_name {
                for state in ["ACTIVE", "DONE"] {
                    target.push(
                        serde_json::json!({
                            "event": "step_update",
                            "step_update": {
                                "conversation_id": session_id,
                                "step_type": "tool",
                                "step_index": step_index + 1,
                                "state": state,
                                "tool_name": tool,
                                "tool_info": { "parameters": { "Path": "src/lib.rs" } }
                            }
                        })
                        .to_string(),
                    );
                }
            }
        } else {
            let msg_id = format!("msg_t{turn_idx}_c{call_idx}");
            let content = if let Some(tool) = &call.tool_name {
                serde_json::json!([{
                    "type": "tool_use",
                    "id": format!("tu_t{turn_idx}_c{call_idx}"),
                    "name": tool,
                    "input": { "file_path": "src/lib.rs" }
                }])
            } else {
                serde_json::json!([{
                    "type": "text",
                    "text": format!("turn {turn_idx} call {call_idx} ok")
                }])
            };
            let usage_obj = serde_json::json!({
                "input_tokens": call.input_tokens,
                "output_tokens": call.output_tokens,
                "cache_read_input_tokens": call.cache_read_tokens,
                "cache_creation_input_tokens": call.cache_write_tokens
            });
            target.push(
                serde_json::json!({
                    "type": "assistant",
                    "parent_tool_use_id": serde_json::Value::Null,
                    "session_id": session_id,
                    "message": {
                        "id": msg_id,
                        "model": model,
                        "role": "assistant",
                        "content": content,
                        "usage": usage_obj
                    }
                })
                .to_string(),
            );
            if call.tool_name.is_some() {
                target.push(
                    serde_json::json!({
                        "type": "user",
                        "message": {
                            "role": "user",
                            "content": [{
                                "type": "tool_result",
                                "tool_use_id": format!("tu_t{turn_idx}_c{call_idx}"),
                                "content": "ok"
                            }]
                        }
                    })
                    .to_string(),
                );
            }
        }
    }

    session.input_tokens = session.input_tokens.saturating_add(sum_in);
    session.output_tokens = session.output_tokens.saturating_add(sum_out);
    session.cache_read_tokens = session.cache_read_tokens.saturating_add(sum_cr);
    session.cache_write_tokens = session.cache_write_tokens.saturating_add(sum_cw);
    session.cost_usd += sum_cost;

    let result_line = if is_agy {
        let mut usage_obj = serde_json::json!({
            "input_tokens": session.input_tokens,
            "output_tokens": session.output_tokens,
            "cache_read_tokens": session.cache_read_tokens,
            "cache_write_tokens": session.cache_write_tokens
        });
        if let Some(win) = turn.context_window.filter(|&w| w > 0) {
            usage_obj["context_window"] = serde_json::json!(win);
        }
        serde_json::json!({
            "event": "result",
            "result": {
                "conversation_id": session_id,
                "status": "SUCCESS",
                "response": format!("turn {turn_idx} complete"),
                "usage": usage_obj
            }
        })
        .to_string()
    } else {
        let mut obj = serde_json::json!({
            "type": "result",
            "subtype": "success",
            "session_id": session_id,
            "result": format!("turn {turn_idx} complete"),
            "is_error": false,
            "total_cost_usd": session.cost_usd,
            "usage": {
                "input_tokens": sum_in,
                "output_tokens": sum_out,
                "cache_read_input_tokens": sum_cr,
                "cache_creation_input_tokens": sum_cw,
                "iterations": turn.calls.last().map(|call| serde_json::json!([{
                    "type": "message",
                    "input_tokens": call.input_tokens,
                    "output_tokens": call.output_tokens,
                    "cache_read_input_tokens": call.cache_read_tokens,
                    "cache_creation_input_tokens": call.cache_write_tokens
                }]))
            }
        });
        if let Some(win) = turn.context_window.filter(|&w| w > 0) {
            obj["modelUsage"] = serde_json::json!({
                model: {
                    "inputTokens": session.input_tokens,
                    "outputTokens": session.output_tokens,
                    "cacheReadInputTokens": session.cache_read_tokens,
                    "cacheCreationInputTokens": session.cache_write_tokens,
                    "costUSD": session.cost_usd,
                    "contextWindow": win
                }
            });
        }
        obj.to_string()
    };

    (before_hold, after_hold, result_line)
}

/// Unix body of [`create_scripted_usage_mock_cli`]. A raw string: Python needs its indentation,
/// which `\` line continuations would strip.
#[cfg(not(windows))]
const SCRIPTED_MOCK_PY: &str = r#"#!/usr/bin/env python3
import json, os, sys, time

with open(__ARGS_LOG__, 'a') as f:
    for a in sys.argv[1:]:
        f.write(a + '\n')
with open(__SCRIPT__) as f:
    cfg = json.load(f)
spawn_num = 1
if os.path.exists(__COUNTER__):
    with open(__COUNTER__) as f:
        spawn_num = int(f.read().strip()) + 1
with open(__COUNTER__, 'w') as f:
    f.write(str(spawn_num))
print(cfg['init_line'], flush=True)
turn_idx = 0
# readline, not `for line in sys.stdin`: a turn must be handled as soon as its line arrives.
for line in iter(sys.stdin.readline, ''):
    line = line.rstrip('\r\n')
    if __USER_TAG__ not in line:
        continue
    with open(__STDIN_LOG__, 'a') as f:
        f.write(line + '\n')
    if spawn_num == 1 and turn_idx < len(cfg['turns']):
        t = cfg['turns'][turn_idx]
        turn_idx += 1
        for ev in t['before_hold']:
            print(ev, flush=True)
        gate = t.get('hold_after_first_call_file')
        while gate and not os.path.exists(gate):
            time.sleep(0.02)
        for ev in t['after_hold']:
            print(ev, flush=True)
        gate = t.get('hold_before_result_file')
        while gate and not os.path.exists(gate):
            time.sleep(0.02)
        print(t['result_line'], flush=True)
    else:
        for ev in cfg['fallback_before']:
            print(ev, flush=True)
        print(cfg['fallback_result'], flush=True)
"#;

/// Create a mock stream-json CLI (`claude` or `agy`) that emits scripted multi-call turns
/// (one turn per stdin user turn; if a handoff respawns the CLI, a counter file lets the
/// respawned instance know it is a fresh process and emit small fresh-session usage).
pub fn create_scripted_usage_mock_cli(
    dir: &Path,
    name: &str,
    cli: &str,
    model: &str,
    args_log: &Path,
    stdin_log: &Path,
    turns: &[MockUsageTurn],
) -> PathBuf {
    let is_agy = cli.eq_ignore_ascii_case("agy") || cli.eq_ignore_ascii_case("antigravity");
    let session_id = if is_agy {
        format!("conv_w4_{name}")
    } else {
        format!("sess_w4_{name}")
    };
    let expected_tag = if is_agy {
        r#""event":"user""#
    } else {
        r#""type":"user""#
    };
    let init_line = if is_agy {
        serde_json::json!({
            "event": "init",
            "conversation_id": session_id,
            "init": { "model": model }
        })
        .to_string()
    } else {
        serde_json::json!({
            "type": "system",
            "subtype": "init",
            "session_id": session_id,
            "model": model
        })
        .to_string()
    };

    // Track spawns across respawns so the first spawn runs `turns` and a respawned process
    // emits small fresh-context usage (instead of re-triggering handoff immediately).
    let spawn_counter = dir.join(format!("mock_{name}_spawns.count"));
    let script_file = dir.join(format!("mock_{name}_turns.json"));

    let mut session_totals = MockSessionTotals::default();
    let mut rendered_turns = Vec::with_capacity(turns.len());
    for (idx, turn) in turns.iter().enumerate() {
        let (before_hold, after_hold, result_line) =
            render_mock_turn_ndjson(cli, &session_id, model, idx + 1, turn, &mut session_totals);
        rendered_turns.push(serde_json::json!({
            "before_hold": before_hold,
            "after_hold": after_hold,
            "result_line": result_line,
            "hold_after_first_call_file": turn.hold_after_first_call_file.as_ref().map(|p| p.to_string_lossy().into_owned()),
            "hold_before_result_file": turn.hold_before_result_file.as_ref().map(|p| p.to_string_lossy().into_owned()),
        }));
    }

    let fallback_turn = MockUsageTurn {
        calls: vec![MockModelCall {
            input_tokens: 120,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            output_tokens: 30,
            cost_usd: 0.001,
            tool_name: None,
        }],
        context_window: turns.last().and_then(|t| t.context_window),
        hold_before_result_file: None,
        hold_after_first_call_file: None,
    };
    let mut fresh_totals = MockSessionTotals::default();
    let (fb_before, _, fb_result) = render_mock_turn_ndjson(
        cli,
        &format!("{session_id}_respawn"),
        model,
        99,
        &fallback_turn,
        &mut fresh_totals,
    );

    let payload = serde_json::json!({
        "init_line": init_line,
        "turns": rendered_turns,
        "fallback_before": fb_before,
        "fallback_result": fb_result,
    });
    fs::write(
        &script_file,
        serde_json::to_string_pretty(&payload).expect("serialize mock turns"),
    )
    .expect("write mock turns json");

    #[cfg(windows)]
    {
        let ps1_path = dir.join(format!("mock_{name}.ps1"));
        let stdin_escaped = stdin_log.to_string_lossy().replace('\'', "''");
        let script_escaped = script_file.to_string_lossy().replace('\'', "''");
        let counter_escaped = spawn_counter.to_string_lossy().replace('\'', "''");

        let ps1 = format!(
            "$stdinLog = '{stdin_escaped}'\r\n\
             $cfg = Get-Content -LiteralPath '{script_escaped}' -Raw | ConvertFrom-Json\r\n\
             $spawnNum = 1\r\n\
             if (Test-Path -LiteralPath '{counter_escaped}') {{\r\n\
                 $spawnNum = ([int](Get-Content -LiteralPath '{counter_escaped}' -Raw).Trim()) + 1\r\n\
             }}\r\n\
             [System.IO.File]::WriteAllText('{counter_escaped}', $spawnNum.ToString())\r\n\
             [Console]::Out.WriteLine($cfg.init_line)\r\n\
             [Console]::Out.Flush()\r\n\
             $turnIdx = 0\r\n\
             while ($null -ne ($line = [Console]::In.ReadLine())) {{\r\n\
                 if ($line.Contains('{expected_tag}')) {{\r\n\
                     [System.IO.File]::AppendAllText($stdinLog, $line + \"`n\")\r\n\
                     if ($spawnNum -eq 1 -and $turnIdx -lt $cfg.turns.Count) {{\r\n\
                         $t = $cfg.turns[$turnIdx]\r\n\
                         $turnIdx++\r\n\
                         foreach ($ev in $t.before_hold) {{ [Console]::Out.WriteLine($ev) }}\r\n\
                         [Console]::Out.Flush()\r\n\
                         if ($null -ne $t.hold_after_first_call_file -and $t.hold_after_first_call_file -ne '') {{\r\n\
                             while (-not (Test-Path -LiteralPath $t.hold_after_first_call_file)) {{ Start-Sleep -Milliseconds 20 }}\r\n\
                         }}\r\n\
                         foreach ($ev in $t.after_hold) {{ [Console]::Out.WriteLine($ev) }}\r\n\
                         [Console]::Out.Flush()\r\n\
                         if ($null -ne $t.hold_before_result_file -and $t.hold_before_result_file -ne '') {{\r\n\
                             while (-not (Test-Path -LiteralPath $t.hold_before_result_file)) {{ Start-Sleep -Milliseconds 20 }}\r\n\
                         }}\r\n\
                         [Console]::Out.WriteLine($t.result_line)\r\n\
                     }} else {{\r\n\
                         foreach ($ev in $cfg.fallback_before) {{ [Console]::Out.WriteLine($ev) }}\r\n\
                         [Console]::Out.WriteLine($cfg.fallback_result)\r\n\
                     }}\r\n\
                 }}\r\n\
                 [Console]::Out.Flush()\r\n\
             }}\r\n"
        );
        fs::write(&ps1_path, ps1).expect("write scripted mock .ps1");

        let cmd_path = dir.join(format!("mock_{name}.cmd"));
        let args_str = args_log.to_string_lossy();
        let ps1_str = ps1_path.to_string_lossy();
        let cmd = format!(
            "@echo off\r\n\
             :argloop\r\n\
             if \"%~1\"==\"\" goto argdone\r\n\
             >> \"{args_str}\" echo.%~1\r\n\
             shift\r\n\
             goto argloop\r\n\
             :argdone\r\n\
             powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File \"{ps1_str}\"\r\n"
        );
        fs::write(&cmd_path, cmd).expect("write scripted mock .cmd");
        cmd_path
    }

    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        let py_path = dir.join(format!("mock_{name}.py"));
        let stdin_str = stdin_log.to_string_lossy();
        let script_str = script_file.to_string_lossy();
        let counter_str = spawn_counter.to_string_lossy();
        let args_str = args_log.to_string_lossy();

        // `{:?}` of a path is also a valid Python string literal.
        let py = SCRIPTED_MOCK_PY
            .replace("__ARGS_LOG__", &format!("{args_str:?}"))
            .replace("__SCRIPT__", &format!("{script_str:?}"))
            .replace("__COUNTER__", &format!("{counter_str:?}"))
            .replace("__STDIN_LOG__", &format!("{stdin_str:?}"))
            .replace("__USER_TAG__", &format!("{expected_tag:?}"));
        fs::write(&py_path, py).expect("write scripted mock .py");
        let mut perms = fs::metadata(&py_path).expect("metadata").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&py_path, perms).expect("chmod +x");
        py_path
    }
}

/// Create a mock stream-json CLI executable that:
/// 1. Records every CLI argument (one per line) to `args_log`.
/// 2. Emits valid NDJSON events on stdout (`agy` speaks the real `agy 1.6.3` `event`-tagged
///    protocol: `init`, `step_update`, `result`; `claude` speaks `type`-tagged stream-json)
///    with realistic multi-call usage (two small calls per turn so existing tests' thresholds
///    stay untouched while exercising multi-call usage parsing).
/// 3. Reads lines continuously from stdin, validating the vendor user-turn envelope
///    (`"event":"user"` for `agy`, `"type":"user"` for `claude`) and appending each received line
///    to `stdin_log`.
pub fn create_stdin_recording_mock_cli(
    dir: &Path,
    name: &str,
    cli: &str,
    args_log: &Path,
    stdin_log: &Path,
) -> PathBuf {
    create_mock_cli_with_turn_control(dir, name, cli, args_log, stdin_log, MockTurnMode::Immediate)
}

/// Variant of [`create_stdin_recording_mock_cli`] with explicit control over `TurnComplete` timing.
pub fn create_mock_cli_with_turn_control(
    dir: &Path,
    name: &str,
    cli: &str,
    args_log: &Path,
    stdin_log: &Path,
    turn_mode: MockTurnMode,
) -> PathBuf {
    let is_agy = cli.eq_ignore_ascii_case("agy") || cli.eq_ignore_ascii_case("antigravity");
    let session_id = if is_agy {
        format!("conv_mock_{name}_01")
    } else {
        format!("sess_mock_{name}_01")
    };
    let model = if is_agy {
        "gemini-4-neon-high"
    } else {
        "sonnet"
    };

    let (
        init_line,
        ready_call1,
        ready_step,
        ready_result,
        ack_call1,
        ack_step,
        ack_result,
        expected_tag,
    ) = if is_agy {
        (
            format!(
                r#"{{"event":"init","conversation_id":"{session_id}","init":{{"model":"{model}"}}}}"#
            ),
            r#"{"event":"step_update","step_update":{"step_type":"tool","step_index":1,"state":"DONE","tool_name":"read_file","tool_info":{"output":"ok"},"usage":{"input_tokens":60,"output_tokens":10}}}"#.to_string(),
            r#"{"event":"step_update","step_update":{"step_type":"agent_response","step_index":2,"text_delta":"Mock agy ready","usage":{"input_tokens":40,"cache_read_tokens":70,"output_tokens":10}}}"#.to_string(),
            format!(
                r#"{{"event":"result","result":{{"conversation_id":"{session_id}","status":"SUCCESS","response":"Mock agy ready","usage":{{"input_tokens":100,"cache_read_tokens":70,"output_tokens":20}}}}}}"#
            ),
            r#"{"event":"step_update","step_update":{"step_type":"tool","step_index":3,"state":"DONE","tool_name":"read_file","tool_info":{"output":"ok"},"usage":{"input_tokens":30,"cache_read_tokens":120,"output_tokens":15}}}"#.to_string(),
            r#"{"event":"step_update","step_update":{"step_type":"agent_response","step_index":4,"text_delta":"Mock agy received prompt","usage":{"input_tokens":20,"cache_read_tokens":165,"output_tokens":15}}}"#.to_string(),
            format!(
                r#"{{"event":"result","result":{{"conversation_id":"{session_id}","status":"SUCCESS","response":"ack","usage":{{"input_tokens":150,"cache_read_tokens":355,"output_tokens":50}}}}}}"#
            ),
            r#""event":"user""#,
        )
    } else {
        (
            format!(
                r#"{{"type":"system","subtype":"init","session_id":"{session_id}","model":"{model}"}}"#
            ),
            format!(
                r#"{{"type":"assistant","message":{{"id":"msg_init_1","model":"{model}","role":"assistant","content":[{{"type":"tool_use","id":"tu_init_1","name":"Read","input":{{"file_path":"src/lib.rs"}}}}],"usage":{{"input_tokens":60,"output_tokens":10}}}}}}"#
            ),
            format!(
                r#"{{"type":"assistant","message":{{"id":"msg_init_2","model":"{model}","role":"assistant","content":[{{"type":"text","text":"Mock {cli} ready"}}],"usage":{{"input_tokens":40,"cache_read_input_tokens":70,"output_tokens":10}}}}}}"#
            ),
            format!(
                r#"{{"type":"result","session_id":"{session_id}","result":"Mock {cli} ready","is_error":false,"total_cost_usd":0.01,"usage":{{"input_tokens":100,"cache_read_input_tokens":70,"output_tokens":20}}}}"#
            ),
            format!(
                r#"{{"type":"assistant","message":{{"id":"msg_ack_1","model":"{model}","role":"assistant","content":[{{"type":"tool_use","id":"tu_ack_1","name":"Read","input":{{"file_path":"src/lib.rs"}}}}],"usage":{{"input_tokens":30,"cache_read_input_tokens":120,"output_tokens":5}}}}}}"#
            ),
            format!(
                r#"{{"type":"assistant","message":{{"id":"msg_ack_2","model":"{model}","role":"assistant","content":[{{"type":"text","text":"Mock {cli} received prompt"}}],"usage":{{"input_tokens":20,"cache_read_input_tokens":155,"output_tokens":5}}}}}}"#
            ),
            format!(
                r#"{{"type":"result","session_id":"{session_id}","result":"ack","is_error":false,"total_cost_usd":0.01,"usage":{{"input_tokens":50,"cache_read_input_tokens":275,"output_tokens":10}}}}"#
            ),
            r#""type":"user""#,
        )
    };

    #[cfg(windows)]
    {
        let ps1_path = dir.join(format!("mock_{name}.ps1"));
        let stdin_escaped = stdin_log.to_string_lossy().replace('\'', "''");
        let turn_completion_block = match &turn_mode {
            MockTurnMode::Immediate => {
                format!("        [Console]::Out.WriteLine('{ack_result}')\r\n")
            }
            MockTurnMode::HoldOpen => String::new(),
            MockTurnMode::WaitForFile(release_path) => {
                let rel_escaped = release_path.to_string_lossy().replace('\'', "''");
                format!(
                    "        [Console]::Out.Flush()\r\n\
                     if ($line.Contains('SHADOW GATE FAILURE:')) {{\r\n\
                         while (-not (Test-Path -LiteralPath '{rel_escaped}')) {{ Start-Sleep -Milliseconds 20 }}\r\n\
                     }}\r\n\
                     [Console]::Out.WriteLine('{ack_result}')\r\n"
                )
            }
        };
        let ps1 = format!(
            "$stdinLog = '{stdin_escaped}'\r\n\
             [System.IO.File]::WriteAllText($stdinLog + '.token', \"$env:RLY_AGENT_TOKEN\")\r\n\
             [Console]::Out.WriteLine('{init_line}')\r\n\
             [Console]::Out.WriteLine('{ready_call1}')\r\n\
             [Console]::Out.WriteLine('{ready_step}')\r\n\
             [Console]::Out.WriteLine('{ready_result}')\r\n\
             [Console]::Out.Flush()\r\n\
             while ($null -ne ($line = [Console]::In.ReadLine())) {{\r\n\
                 if ($line.Contains('{expected_tag}')) {{\r\n\
                     [System.IO.File]::AppendAllText($stdinLog, $line + \"`n\")\r\n\
                     [Console]::Out.WriteLine('{ack_call1}')\r\n\
                     [Console]::Out.WriteLine('{ack_step}')\r\n\
             {turn_completion_block}\
                 }} else {{\r\n\
                     [Console]::Out.WriteLine('{{\"event\":\"result\",\"result\":{{\"conversation_id\":\"{session_id}\",\"status\":\"ERROR\",\"error\":{{\"message\":\"unexpected stdin envelope\"}}}}}}')\r\n\
                 }}\r\n\
                 [Console]::Out.Flush()\r\n\
             }}\r\n"
        );
        fs::write(&ps1_path, ps1).expect("write mock .ps1");

        let cmd_path = dir.join(format!("mock_{name}.cmd"));
        let args_str = args_log.to_string_lossy();
        let ps1_str = ps1_path.to_string_lossy();
        let cmd = format!(
            "@echo off\r\n\
             :argloop\r\n\
             if \"%~1\"==\"\" goto argdone\r\n\
             >> \"{args_str}\" echo.%~1\r\n\
             shift\r\n\
             goto argloop\r\n\
             :argdone\r\n\
             powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File \"{ps1_str}\"\r\n"
        );
        fs::write(&cmd_path, cmd).expect("write mock .cmd");
        cmd_path
    }

    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        let sh_path = dir.join(format!("mock_{name}.sh"));
        let args_str = args_log.to_string_lossy();
        let stdin_str = stdin_log.to_string_lossy();
        let turn_completion_block = match &turn_mode {
            MockTurnMode::Immediate => format!("      printf '%s\\n' '{ack_result}'\n"),
            MockTurnMode::HoldOpen => String::new(),
            MockTurnMode::WaitForFile(release_path) => {
                let rel_str = release_path.to_string_lossy();
                format!(
                    "      case \"$line\" in\n\
                             *'SHADOW GATE FAILURE:'*)\n\
                               while [ ! -f \"{rel_str}\" ]; do sleep 0.02; done\n\
                               ;;\n\
                           esac\n\
                           printf '%s\\n' '{ack_result}'\n"
                )
            }
        };
        let sh = format!(
            "#!/usr/bin/env sh\n\
             for a in \"$@\"; do printf '%s\\n' \"$a\" >> \"{args_str}\"; done\n\
             printf '%s' \"$RLY_AGENT_TOKEN\" > \"{stdin_str}.token\"\n\
             printf '%s\\n' '{init_line}'\n\
             printf '%s\\n' '{ready_call1}'\n\
             printf '%s\\n' '{ready_step}'\n\
             printf '%s\\n' '{ready_result}'\n\
             while IFS= read -r line; do\n\
               case \"$line\" in\n\
                 *'{expected_tag}'*)\n\
                   printf '%s\\n' \"$line\" >> \"{stdin_str}\"\n\
                   printf '%s\\n' '{ack_call1}'\n\
                   printf '%s\\n' '{ack_step}'\n\
             {turn_completion_block}\
                   ;;\n\
                 *)\n\
                   printf '%s\\n' '{{\"event\":\"result\",\"result\":{{\"conversation_id\":\"{session_id}\",\"status\":\"ERROR\",\"error\":{{\"message\":\"unexpected stdin envelope\"}}}}}}'\n\
                   ;;\n\
               esac\n\
             done\n"
        );
        fs::write(&sh_path, sh).expect("write mock .sh");
        let mut perms = fs::metadata(&sh_path).expect("metadata").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&sh_path, perms).expect("chmod +x");
        sh_path
    }
}

/// Decode all text prompts written to a mock agent's `stdin_log` (NDJSON user turns).
pub fn decode_mock_stdin_prompts(stdin_log: &Path) -> Vec<String> {
    let Ok(raw) = fs::read_to_string(stdin_log) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            if let Some(arr) = val.pointer("/message/content").and_then(Value::as_array) {
                let mut parts = Vec::new();
                for item in arr {
                    if let Some(t) = item.get("text").and_then(Value::as_str) {
                        parts.push(t);
                    }
                }
                if !parts.is_empty() {
                    out.push(parts.join("\n"));
                    continue;
                }
            }
        }
        out.push(trimmed.to_string());
    }
    out
}
