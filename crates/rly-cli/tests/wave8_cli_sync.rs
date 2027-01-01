//! Wave 8: `rly ws sync` brings a branch's commits into a workspace (`KNOWN-LIMITS.md` 2.5), and
//! `rly sync` the checkout up to what a promote moved its branch to (2.18).

mod common;

use std::fs;
use std::path::PathBuf;

use common::agent::running_agent;
use common::daemon::Daemon;
use common::{
    default_rust_fixture_config, fast_rust_verify_cmd, list_state_nodes, read_file_utf8,
    resolve_workspace_path, run_git_ok, run_rly, run_rly_json, run_rly_ok,
    run_rly_with_stdin_and_env, write_file_utf8, FixtureOptions, TestRepo,
};
use rly_core::{
    AgentRole, GateRunOutcome, VerificationState, WorkspaceSyncResponse, ENV_AGENT_TOKEN,
};
use serde_json::json;

const FILE: &str = "src/auth.rs";
const ON_MAIN: &str =
    "pub fn verify_token(_: &str, token: &str) -> bool {\n    token.len() > 3\n}\n";
const IN_WORKSPACE: &str =
    "pub fn verify_token(_: &str, token: &str) -> bool {\n    token.len() > 5\n}\n";
const RESOLVED: &str =
    "pub fn verify_token(_: &str, token: &str) -> bool {\n    token.len() > 4\n}\n";

/// A repository with the workspace `ws-a`, and its folder.
fn bench() -> (TestRepo, PathBuf) {
    let repo = TestRepo::new_rust_fixture(FixtureOptions {
        config: Some(default_rust_fixture_config(fast_rust_verify_cmd())),
        ..Default::default()
    });
    run_rly_ok(&repo.root, &["init"]);
    run_rly_ok(&repo.root, &["ws", "create", "ws-a"]);
    let workspace = resolve_workspace_path(&repo.root, "ws-a");
    (repo, workspace)
}

fn commit(repo: &TestRepo, file: &str, text: &str) {
    write_file_utf8(&repo.root.join(file), text);
    run_git_ok(&repo.root, &["add", file]);
    run_git_ok(&repo.root, &["commit", "-m", "by a person"]);
}

fn checkpoint(repo: &TestRepo, ready: bool) {
    let mut args = vec!["checkpoint", "ws-a", "-m", "work"];
    args.extend(ready.then_some("--ready"));
    run_rly_ok(&repo.root, &args);
}

fn sync(repo: &TestRepo) -> WorkspaceSyncResponse {
    let synced = run_rly_json(&repo.root, &["ws", "sync", "ws-a", "--json"]);
    serde_json::from_value(synced).expect("WorkspaceSyncResponse")
}

/// The gate verifies the one state that waits, and it lands on `main`.
fn verify_and_promote(repo: &TestRepo) {
    let outcome = run_rly_json(&repo.root, &["gate", "run", "--json"]);
    let outcome: GateRunOutcome = serde_json::from_value(outcome).expect("GateRunOutcome");
    assert_eq!(outcome.processed.len(), 1, "{outcome:?}");
    assert!(outcome.processed[0].state.is_integrated(), "{outcome:?}");
    run_rly_ok(&repo.root, &["promote"]);
    assert_eq!(common::git_status_porcelain(&repo.root).trim(), "");
}

/// Everything a command said, which failed.
fn refused(repo: &TestRepo, args: &[&str]) -> String {
    let out = run_rly(&repo.root, args);
    let said = format!("{}{}", out.stdout, out.stderr);
    assert!(!out.status.success(), "{args:?} must fail: {said}");
    said
}

#[test]
fn a_workspace_behind_main_is_synced_and_its_work_is_promoted() {
    let (repo, workspace) = bench();
    write_file_utf8(&workspace.join("FEATURE.md"), "begun\n");
    checkpoint(&repo, false);
    commit(&repo, "src/limits.rs", "pub const MAX: u64 = 7;\n");

    let said = run_rly_ok(&repo.root, &["ws", "sync", "ws-a"]).stdout;
    let tip = run_git_ok(&repo.root, &["rev-parse", "main"]);
    let commit = &tip.trim()[..7];
    assert!(
        said.contains("with `main`") && said.contains(commit),
        "{said}"
    );
    assert!(said.contains("not queued for the gate"), "{said}");
    assert!(!said.contains("conflict"), "{said}");
    let synced = list_state_nodes(&repo.root).pop().expect("a state");
    assert!(said.contains(&synced.id), "{said}");
    assert_eq!(synced.verification, VerificationState::Unverified);
    assert!(workspace.join("src/limits.rs").is_file());
    assert_eq!(read_file_utf8(&workspace.join("FEATURE.md")), "begun\n");

    // Only compiles together with what `main` has got meanwhile.
    let lib = read_file_utf8(&workspace.join("src/lib.rs"));
    let lib = format!("pub mod limits;\npub const TWICE: u64 = 2 * limits::MAX;\n{lib}");
    write_file_utf8(&workspace.join("src/lib.rs"), &lib);
    checkpoint(&repo, true);
    verify_and_promote(&repo);
    assert_eq!(read_file_utf8(&repo.root.join("src/lib.rs")), lib);
    for file in ["src/limits.rs", "FEATURE.md"] {
        assert!(repo.root.join(file).is_file(), "{file}");
    }

    let states = list_state_nodes(&repo.root).len();
    assert!(sync(&repo).up_to_date);
    let said = run_rly_ok(&repo.root, &["ws", "sync", "ws-a"]).stdout;
    assert!(said.contains("already up to date with `main`"), "{said}");
    assert_eq!(list_state_nodes(&repo.root).len(), states);
}

#[test]
fn a_conflict_is_listed_and_marked_in_the_file_and_its_resolution_is_promoted() {
    let (repo, workspace) = bench();
    write_file_utf8(&workspace.join(FILE), IN_WORKSPACE);
    checkpoint(&repo, false);
    commit(&repo, FILE, ON_MAIN);

    let out = run_rly_ok(&repo.root, &["ws", "sync", "ws-a"]);
    for part in ["1 file(s)", FILE, "conflict markers", "rly checkpoint ws-a"] {
        assert!(out.stdout.contains(part), "no {part:?} in: {}", out.stdout);
    }
    let marked = read_file_utf8(&workspace.join(FILE));
    for part in ["<<<<<<<", "> 3", "=======", "> 5", ">>>>>>>"] {
        assert!(marked.contains(part), "no {part:?} in: {marked}");
    }
    let outcome = run_rly_json(&repo.root, &["gate", "run", "--json"]);
    assert_eq!(outcome["processed"], json!([]), "nothing may be queued");

    write_file_utf8(&workspace.join(FILE), RESOLVED);
    checkpoint(&repo, true);
    verify_and_promote(&repo);
    assert_eq!(read_file_utf8(&repo.root.join(FILE)), RESOLVED);
}

#[test]
fn the_files_in_conflict_are_in_the_json_too() {
    let (repo, workspace) = bench();
    write_file_utf8(&workspace.join(FILE), IN_WORKSPACE);
    checkpoint(&repo, false);
    commit(&repo, FILE, ON_MAIN);
    let synced = sync(&repo);
    assert_eq!(synced.conflict_files, [FILE]);
    assert_eq!(synced.workspace_name, "ws-a");
    assert!(!synced.up_to_date && synced.state_id.is_some());
}

#[test]
fn edits_without_a_checkpoint_are_refused_and_kept() {
    let (repo, workspace) = bench();
    commit(&repo, FILE, ON_MAIN);
    write_file_utf8(&workspace.join(FILE), IN_WORKSPACE);
    let said = refused(&repo, &["ws", "sync", "ws-a"]);
    assert!(said.contains("rly checkpoint ws-a"), "{said}");
    assert_eq!(read_file_utf8(&workspace.join(FILE)), IN_WORKSPACE);
    assert!(list_state_nodes(&repo.root).is_empty());
}

#[test]
fn onto_names_another_branch() {
    let (repo, workspace) = bench();
    run_git_ok(&repo.root, &["switch", "-q", "-c", "dev"]);
    commit(&repo, "DEV.md", "only here\n");
    run_git_ok(&repo.root, &["switch", "-q", "main"]);

    assert!(sync(&repo).up_to_date);
    assert!(!workspace.join("DEV.md").exists());
    let said = run_rly_ok(&repo.root, &["ws", "sync", "ws-a", "--onto", "dev"]).stdout;
    assert!(said.contains("with `dev`"), "{said}");
    assert!(workspace.join("DEV.md").is_file());

    let said = refused(&repo, &["ws", "sync", "ws-a", "--onto", "nope"]);
    assert!(said.contains("no branch `nope`"), "{said}");
    let said = refused(&repo, &["ws", "sync", "nobody"]);
    assert!(said.contains("Workspace not found: nobody"), "{said}");
}

/// `main` has moved to what was promoted, and its checkout has not followed.
fn left_behind() -> TestRepo {
    let (repo, workspace) = bench();
    write_file_utf8(&workspace.join("FEATURE.md"), "done\n");
    checkpoint(&repo, true);
    run_rly_ok(&repo.root, &["gate", "run"]);
    let lock = repo.root.join(".git/index.lock");
    write_file_utf8(&lock, "");
    let said = refused(&repo, &["promote"]);
    assert!(said.contains("the checkout was not updated"), "{said}");
    fs::remove_file(&lock).expect("unlock the index");
    repo
}

#[test]
fn rly_sync_says_which_branch_to_switch_to() {
    let repo = left_behind();
    run_git_ok(&repo.root, &["switch", "-q", "-c", "other"]);
    let said = refused(&repo, &["sync"]);
    for part in ["is that of `main`", "`git switch main`", "`rly sync`"] {
        assert!(said.contains(part), "no {part:?} in: {said}");
    }
    assert!(!repo.root.join("FEATURE.md").exists());

    // What it says to do is what helps.
    run_git_ok(&repo.root, &["switch", "-q", "main"]);
    run_rly_ok(&repo.root, &["sync"]);
    assert!(repo.root.join("FEATURE.md").is_file());
}

#[test]
fn rly_sync_says_when_the_branch_has_moved_on() {
    let repo = left_behind();
    run_git_ok(
        &repo.root,
        &["commit", "--allow-empty", "-m", "by a person"],
    );
    let said = run_rly_ok(&repo.root, &["sync"]).stdout;
    for part in ["Nothing was changed", "`main` has moved on", "`git status`"] {
        assert!(said.contains(part), "no {part:?} in: {said}");
    }
    assert!(!repo.root.join("FEATURE.md").exists());
    let said = run_rly_ok(&repo.root, &["sync"]).stdout;
    assert!(said.contains("Nothing to do"), "{said}");
}

#[test]
fn rly_sync_brings_a_checkout_in_line_that_a_promote_left_behind() {
    let (repo, workspace) = bench();
    let said = run_rly_ok(&repo.root, &["sync"]).stdout;
    assert!(said.contains("Nothing to do"), "{said}");

    write_file_utf8(&workspace.join("FEATURE.md"), "done\n");
    checkpoint(&repo, true);
    run_rly_ok(&repo.root, &["gate", "run"]);
    let lock = repo.root.join(".git/index.lock");
    write_file_utf8(&lock, "");
    let said = refused(&repo, &["promote"]);
    assert!(said.contains("the checkout was not updated"), "{said}");
    assert!(said.contains("`rly sync`"), "{said}");
    let said = refused(&repo, &["sync"]);
    assert!(said.contains("the checkout was not updated"), "{said}");
    assert!(!repo.root.join("FEATURE.md").exists());

    fs::remove_file(&lock).expect("unlock the index");
    let synced = run_rly_json(&repo.root, &["sync", "--json"]);
    let tip = run_git_ok(&repo.root, &["rev-parse", "main"]);
    assert_eq!(
        synced,
        json!({ "result": "synced", "branch": "main", "commit": tip.trim() })
    );
    assert_eq!(read_file_utf8(&repo.root.join("FEATURE.md")), "done\n");
    assert_eq!(common::git_status_porcelain(&repo.root).trim(), "");
    let synced = run_rly_json(&repo.root, &["sync", "--json"]);
    assert_eq!(synced["result"], "nothing_to_do");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_daemon_syncs_it_and_its_refusals_are_readable() {
    let (repo, workspace) = bench();
    write_file_utf8(&workspace.join(FILE), IN_WORKSPACE);
    checkpoint(&repo, false);
    commit(&repo, FILE, ON_MAIN);
    let daemon = Daemon::start(&repo.root).await;

    let said = run_rly_ok(&repo.root, &["ws", "sync", "ws-a"]).stdout;
    assert!(
        said.contains(FILE) && said.contains("conflict markers"),
        "{said}"
    );
    assert!(read_file_utf8(&workspace.join(FILE)).contains("<<<<<<<"));
    assert!(sync(&repo).up_to_date);

    commit(&repo, "NOTES.md", "more\n");
    write_file_utf8(&workspace.join(FILE), RESOLVED);
    let said = refused(&repo, &["ws", "sync", "ws-a"]);
    assert!(said.contains("rly checkpoint ws-a"), "{said}");
    assert_eq!(read_file_utf8(&workspace.join(FILE)), RESOLVED);

    // An agent, on the workspace of another.
    checkpoint(&repo, false);
    let mocks = tempfile::tempdir().expect("mock dir");
    let role = AgentRole::Worker;
    let token = running_agent(&daemon.operator, mocks.path(), "worker-1", role, None).await;
    let args = ["ws", "sync", "ws-a"];
    let out = run_rly_with_stdin_and_env(&repo.root, &args, "", &[(ENV_AGENT_TOKEN, &token)]);
    assert!(!out.status.success(), "{}", out.stdout);
    assert!(out.stderr.contains("was refused"), "{}", out.stderr);
    assert!(out.stderr.contains("another workspace"), "{}", out.stderr);
    assert!(!out.stderr.contains(&token), "{}", out.stderr);
    assert!(!workspace.join("NOTES.md").exists());

    // And on its own, which is behind since this commit.
    let own = resolve_workspace_path(&repo.root, "worker-1");
    assert!(own.join("NOTES.md").exists() && !own.join("LATER.md").exists());
    commit(&repo, "LATER.md", "later\n");
    let args = ["ws", "sync", "worker-1"];
    let out = run_rly_with_stdin_and_env(&repo.root, &args, "", &[(ENV_AGENT_TOKEN, &token)]);
    assert!(out.status.success(), "{}", out.stderr);
    assert!(out.stdout.contains("Synced workspace"), "{}", out.stdout);
    assert!(own.join("LATER.md").is_file());
    daemon.stop();
}
