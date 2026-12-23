#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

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

pub fn rly_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rly"))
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

        run_git_ok(&root, &["init", "-b", "main"]);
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
        write_file_utf8(&root.join(".gitignore"), &(gitignore_lines.join("\n") + "\n"));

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
