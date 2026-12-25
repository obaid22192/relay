//! A repository with work the Shadow Gate has verified, ready to promote.

use std::path::{Path, PathBuf};

use rly_core::{RelayConfig, VerificationConfig};

use super::{
    fast_rust_verify_cmd, resolve_workspace_path, run_git_ok, run_rly_ok, write_file_utf8, TestRepo,
};

/// A repository where `ws-a` added `FEATURE.md` and the gate integrated it.
pub fn verified_repo() -> TestRepo {
    let repo = workspace_repo();
    write_file_utf8(&ws_file(&repo.root, "FEATURE.md"), "from the worker\n");
    ready_and_gate(&repo.root, "add feature");
    repo
}

pub fn workspace_repo() -> TestRepo {
    let repo = TestRepo::new_rust_session_fixture(RelayConfig {
        verification: VerificationConfig {
            command: fast_rust_verify_cmd().to_string(),
            timeout_secs: 60,
            max_parallel_verifiers: 1,
            sandbox: Default::default(),
        },
        ..Default::default()
    });
    run_rly_ok(&repo.root, &["init"]);
    run_rly_ok(
        &repo.root,
        &[
            "ws", "create", "ws-a", "--agent", "worker-a", "--cli", "claude",
        ],
    );
    repo
}

pub fn ws_file(root: &Path, file: &str) -> PathBuf {
    resolve_workspace_path(root, "ws-a").join(file)
}

pub fn ready_and_gate(root: &Path, summary: &str) {
    run_rly_ok(root, &["checkpoint", "ws-a", "-m", summary, "--ready"]);
    run_rly_ok(root, &["gate", "run"]);
}

pub fn rev(root: &Path, spec: &str) -> String {
    run_git_ok(root, &["rev-parse", spec]).trim().to_string()
}

pub fn files_of(root: &Path, spec: &str) -> Vec<String> {
    run_git_ok(root, &["ls-tree", "--name-only", spec])
        .lines()
        .map(str::to_string)
        .collect()
}

pub fn commit_on_checked_out_branch(root: &Path) -> String {
    write_file_utf8(&root.join("NOTES.md"), "somebody else's work\n");
    run_git_ok(root, &["add", "NOTES.md"]);
    run_git_ok(root, &["commit", "-m", "docs: somebody else's commit"]);
    rev(root, "HEAD")
}
