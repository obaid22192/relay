//! A commit that lands on the target branch between the gate's verification and the promote is
//! never lost (KNOWN-LIMITS 2.1), and the refusal of a cross-branch follow-up says why (2.2).

mod common;

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use common::daemon::Daemon;
use common::promote::{
    commit_on_checked_out_branch, files_of, ready_and_gate, rev, verified_repo, workspace_repo,
    ws_file,
};
use common::{read_file_utf8, run_git, run_git_ok, run_rly, run_rly_ok, write_file_utf8, TestRepo};
use reqwest::StatusCode;
use rly_core::{
    load_config, relay_db_path, ApiErrorBody, GitCliPlumbing, GitPlumbing, MergeTreeOutcome,
    PromoteApiRequest, PromoteCompiler, PromoteRequest, PromoteResult, Result, RlyError,
    SqliteStateStore, StateStore, ROUTE_PROMOTE,
};
use rly_gate::ShadowGateEngine;

/// Real Git that runs `race` once, right before the first update of a ref outside `refs/relay/`.
struct RacingGit {
    inner: GitCliPlumbing,
    race: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    raced: AtomicBool,
}

impl RacingGit {
    fn before_update(&self, ref_name: &str) {
        if ref_name.starts_with("refs/relay/") {
            return;
        }
        if let Some(race) = self.race.lock().expect("race lock").take() {
            race();
            self.raced.store(true, Ordering::SeqCst);
        }
    }
}

impl GitPlumbing for RacingGit {
    fn repo_root(&self) -> &Path {
        self.inner.repo_root()
    }
    fn head_commit_sha(&self) -> Result<String> {
        self.inner.head_commit_sha()
    }
    fn head_tree_sha(&self) -> Result<String> {
        self.inner.head_tree_sha()
    }
    fn current_branch(&self) -> Result<String> {
        self.inner.current_branch()
    }
    fn is_working_tree_clean(&self) -> Result<bool> {
        self.inner.is_working_tree_clean()
    }
    fn resolve_ref(&self, ref_name: &str) -> Result<Option<String>> {
        self.inner.resolve_ref(ref_name)
    }
    fn update_ref(&self, ref_name: &str, object_sha: &str) -> Result<()> {
        self.before_update(ref_name);
        self.inner.update_ref(ref_name, object_sha)
    }
    fn update_ref_if(
        &self,
        ref_name: &str,
        new_sha: &str,
        expected_old: Option<&str>,
    ) -> Result<bool> {
        self.before_update(ref_name);
        self.inner.update_ref_if(ref_name, new_sha, expected_old)
    }
    fn delete_ref(&self, ref_name: &str) -> Result<()> {
        self.inner.delete_ref(ref_name)
    }
    fn list_tracked_files(&self, tree_sha: &str) -> Result<Vec<String>> {
        self.inner.list_tracked_files(tree_sha)
    }
    fn changed_entries(
        &self,
        old_tree: &str,
        new_tree: &str,
    ) -> Result<Vec<rly_core::ChangedEntry>> {
        self.inner.changed_entries(old_tree, new_tree)
    }
    fn read_tree_file(&self, tree_sha: &str, file_path: &str) -> Result<Option<String>> {
        self.inner.read_tree_file(tree_sha, file_path)
    }
    fn checkpoint_tree(
        &self,
        workspace_id: &str,
        work_tree: &Path,
        state_id: &str,
    ) -> Result<String> {
        self.inner
            .checkpoint_tree(workspace_id, work_tree, state_id)
    }
    fn rewind_tree(&self, workspace_id: &str, work_tree: &Path, tree_sha: &str) -> Result<()> {
        self.inner.rewind_tree(workspace_id, work_tree, tree_sha)
    }
    fn materialize_tree(&self, index_id: &str, work_tree: &Path, tree_sha: &str) -> Result<()> {
        self.inner.materialize_tree(index_id, work_tree, tree_sha)
    }
    fn merge_trees_in_memory(
        &self,
        base_tree: &str,
        ours_tree: &str,
        theirs_tree: &str,
    ) -> Result<MergeTreeOutcome> {
        self.inner
            .merge_trees_in_memory(base_tree, ours_tree, theirs_tree)
    }
    fn commit_tree(&self, tree_sha: &str, parents: &[String], message: &str) -> Result<String> {
        self.inner.commit_tree(tree_sha, parents, message)
    }
    fn sync_head_worktree(&self, tree_sha: &str) -> Result<()> {
        self.inner.sync_head_worktree(tree_sha)
    }
    // Without this the trait's default would stand in: the sync that overwrites edits.
    fn sync_head_worktree_from(&self, old_tree: &str, new_tree: &str) -> Result<()> {
        self.inner.sync_head_worktree_from(old_tree, new_tree)
    }
}

/// Promote to `branch` with `race` injected right before the branch is updated.
fn promote_while(
    root: &Path,
    branch: &str,
    race: impl FnOnce() + Send + 'static,
) -> Result<PromoteResult> {
    let git = Arc::new(RacingGit {
        inner: GitCliPlumbing::new(root).expect("git plumbing"),
        race: Mutex::new(Some(Box::new(race))),
        raced: AtomicBool::new(false),
    });
    let store: Arc<dyn StateStore> =
        Arc::new(SqliteStateStore::open(&relay_db_path(root)).expect("open store"));
    let git_dyn: Arc<dyn GitPlumbing> = git.clone();
    let engine =
        ShadowGateEngine::new(root, store, git_dyn, load_config(root).expect("relay.toml"));
    let result = engine.promote(&PromoteRequest {
        target_branch: Some(branch.to_string()),
        commit_message: Some("feat: promoted".to_string()),
        ..Default::default()
    });
    assert!(
        git.raced.load(Ordering::SeqCst),
        "promote never updated the branch, so nothing raced it: {result:?}"
    );
    result
}

fn assert_promote_conflict(result: Result<PromoteResult>) {
    match result {
        Err(RlyError::PromoteConflict(_)) => {}
        other => panic!("expected a promote conflict, got {other:?}"),
    }
}

#[test]
fn a_commit_that_races_the_ref_update_is_kept() {
    let repo = verified_repo();
    let root = repo.root.clone();

    let result = promote_while(&repo.root, "main", move || {
        commit_on_checked_out_branch(&root);
    });
    let foreign = rev(&repo.root, "main");
    assert_eq!(
        run_git_ok(&repo.root, &["log", "-1", "--format=%s", "main"]).trim(),
        "docs: somebody else's commit",
        "the foreign commit must still be the tip: {result:?}"
    );
    assert_promote_conflict(result);
    assert!(!files_of(&repo.root, "main").contains(&"FEATURE.md".to_string()));
    assert_eq!(
        run_git_ok(&repo.root, &["status", "--porcelain"]).trim(),
        "",
        "a refused promote must leave the working tree alone"
    );

    run_rly_ok(&repo.root, &["gate", "run"]);
    run_rly_ok(&repo.root, &["promote"]);
    assert_eq!(rev(&repo.root, "main^"), foreign);
    let files = files_of(&repo.root, "main");
    for file in ["NOTES.md", "FEATURE.md"] {
        assert!(files.contains(&file.to_string()), "{file}: {files:?}");
    }
}

#[test]
fn a_branch_created_during_the_first_promote_onto_it_is_kept() {
    let repo = verified_repo();
    let root = repo.root.clone();
    assert!(
        !run_git(&repo.root, &["rev-parse", "--verify", "-q", "release"])
            .status
            .success()
    );

    let result = promote_while(&repo.root, "release", move || {
        let commit = run_git_ok(
            &root,
            &[
                "commit-tree",
                "HEAD^{tree}",
                "-p",
                "HEAD",
                "-m",
                "somebody else's release",
            ],
        );
        run_git_ok(&root, &["update-ref", "refs/heads/release", commit.trim()]);
    });
    assert_eq!(
        run_git_ok(&repo.root, &["log", "-1", "--format=%s", "release"]).trim(),
        "somebody else's release",
        "{result:?}"
    );
    assert_promote_conflict(result);
    let foreign = rev(&repo.root, "release");

    run_rly_ok(&repo.root, &["gate", "run"]);
    run_rly_ok(&repo.root, &["promote", "--branch", "release"]);
    assert_eq!(rev(&repo.root, "release^"), foreign);
    assert!(files_of(&repo.root, "release").contains(&"FEATURE.md".to_string()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_daemon_refuses_a_promote_over_a_new_commit_then_keeps_it() {
    let repo = verified_repo();
    let daemon = Daemon::start(&repo.root).await;
    let foreign = commit_on_checked_out_branch(&repo.root);
    let request = PromoteApiRequest::default();

    let resp = daemon.post(ROUTE_PROMOTE, &request).await;
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let body: ApiErrorBody = resp.json().await.expect("ApiErrorBody");
    assert_eq!(body.code.as_deref(), Some("promote_conflict"), "{body:?}");
    assert_eq!(rev(&repo.root, "main"), foreign);

    run_rly_ok(&repo.root, &["gate", "run"]);
    let promoted: PromoteResult = daemon.post_json(ROUTE_PROMOTE, &request).await;
    assert_eq!(promoted.branch, "main");
    assert_eq!(rev(&repo.root, "main^"), foreign);
    let files = files_of(&repo.root, "main");
    for file in ["NOTES.md", "FEATURE.md"] {
        assert!(files.contains(&file.to_string()), "{file}: {files:?}");
    }
    daemon.stop();
}

#[test]
fn a_follow_up_to_work_on_another_branch_names_that_branch() {
    let repo = workspace_repo();
    let version = |v: &str| format!("pub const VERSION: &str = \"{v}\";\n");

    write_file_utf8(&ws_file(&repo.root, "src/unrelated.rs"), &version("0.2.0"));
    ready_and_gate(&repo.root, "bump to 0.2.0");
    run_rly_ok(&repo.root, &["promote", "--branch", "release"]);

    // The same line again: this only applies on top of what `release` has and `main` does not.
    write_file_utf8(&ws_file(&repo.root, "src/unrelated.rs"), &version("0.3.0"));
    ready_and_gate(&repo.root, "bump to 0.3.0");
    let main_tip = rev(&repo.root, "main");

    let refused = run_rly(&repo.root, &["promote"]);
    let message = format!("{}{}", refused.stdout, refused.stderr);
    assert!(!refused.status.success(), "{message}");
    assert!(message.contains("Promote conflict"), "{message}");
    assert!(message.contains("`release`"), "{message}");
    assert!(message.contains("merge"), "{message}");
    assert!(
        !message.contains("moved since verification"),
        "`main` did not move:\n{message}"
    );
    assert_eq!(rev(&repo.root, "main"), main_tip);

    // And the advice works.
    run_git_ok(&repo.root, &["merge", "--no-edit", "release"]);
    run_rly_ok(&repo.root, &["gate", "run"]);
    run_rly_ok(&repo.root, &["promote"]);
    assert_eq!(
        run_git_ok(&repo.root, &["show", "main:src/unrelated.rs"]),
        version("0.3.0")
    );
}

// --- What happens to the checkout between the swap and the sync (review B4, S3; `vcs-core`) ---

const EDIT: &str = "// typed while the promote was running\n";

/// Verified work that changes a tracked file and adds one, so the checkout has to be synced.
fn repo_with_a_verified_change() -> TestRepo {
    let repo = workspace_repo();
    write_file_utf8(
        &ws_file(&repo.root, "src/unrelated.rs"),
        "pub const VERSION: &str = \"0.2.0\";\n",
    );
    write_file_utf8(&ws_file(&repo.root, "FEATURE.md"), "from the worker\n");
    ready_and_gate(&repo.root, "bump and add a feature");
    repo
}

/// Promote onto the checked-out `main` while the user does `meanwhile`.
fn promote_while_the_user(
    repo: &TestRepo,
    meanwhile: impl FnOnce(&Path) + Send + 'static,
) -> Result<PromoteResult> {
    let root = repo.root.clone();
    promote_while(&repo.root, "main", move || meanwhile(&root))
}

/// The branch moved but the checkout could not follow: the error says so, and the work counts as
/// promoted.
fn assert_moved_and_recorded(repo: &TestRepo, before: &str, result: Result<PromoteResult>) {
    let tip = rev(&repo.root, "main");
    assert_ne!(tip, before, "{result:?}");
    let message = match result {
        Err(err @ RlyError::CheckoutNotSynced(_)) => err.to_string(),
        other => panic!("expected `CheckoutNotSynced`, got {other:?}"),
    };
    assert!(message.contains("main"), "{message}");
    assert!(
        message.contains(&tip[..7]),
        "the error must name the commit `main` moved to ({tip}): {message}"
    );

    // Bring the checkout in line, as the user would, then ask again.
    run_git_ok(&repo.root, &["reset", "--hard", "-q"]);
    let again = run_rly(&repo.root, &["promote"]);
    let output = format!("{}{}", again.stdout, again.stderr);
    assert!(!again.status.success(), "{output}");
    assert!(
        output.contains("no unpromoted VERIFIED_INTEGRATED"),
        "the same states must not be promoted twice: {output}"
    );
    assert_eq!(rev(&repo.root, "main"), tip);
}

#[test]
fn an_edit_made_during_a_promote_is_not_overwritten() {
    let repo = repo_with_a_verified_change();
    let before = rev(&repo.root, "main");

    let result = promote_while_the_user(&repo, |root| {
        write_file_utf8(&root.join("src/unrelated.rs"), EDIT);
    });

    assert_eq!(
        read_file_utf8(&repo.root.join("src/unrelated.rs")),
        EDIT,
        "{result:?}"
    );
    assert_moved_and_recorded(&repo, &before, result);
}

#[test]
fn an_untracked_file_in_the_way_is_not_overwritten() {
    let repo = repo_with_a_verified_change();
    let before = rev(&repo.root, "main");

    let result = promote_while_the_user(&repo, |root| {
        write_file_utf8(&root.join("FEATURE.md"), EDIT);
    });

    assert_eq!(
        read_file_utf8(&repo.root.join("FEATURE.md")),
        EDIT,
        "{result:?}"
    );
    assert_moved_and_recorded(&repo, &before, result);
}

#[test]
fn a_locked_index_still_records_what_was_promoted() {
    let repo = repo_with_a_verified_change();
    let before = rev(&repo.root, "main");
    let lock = repo.root.join(".git/index.lock");

    let result = promote_while_the_user(&repo, |root| {
        write_file_utf8(&root.join(".git/index.lock"), "");
    });
    std::fs::remove_file(&lock).expect("remove index.lock");

    assert_moved_and_recorded(&repo, &before, result);
}

#[test]
fn an_edit_the_promote_does_not_touch_stays_and_the_promote_succeeds() {
    let repo = repo_with_a_verified_change();

    let result = promote_while_the_user(&repo, |root| {
        write_file_utf8(&root.join("src/lib.rs"), EDIT);
    });

    assert_eq!(
        read_file_utf8(&repo.root.join("src/lib.rs")),
        EDIT,
        "{result:?}"
    );
    result.expect("an edit elsewhere is no reason to fail");
    assert!(repo.root.join("FEATURE.md").exists());
    assert_eq!(
        run_git_ok(&repo.root, &["status", "--porcelain"]).trim(),
        "M src/lib.rs"
    );
}

#[test]
fn a_switch_during_a_promote_does_not_sync_the_other_branch() {
    let repo = repo_with_a_verified_change();
    run_git_ok(&repo.root, &["branch", "other"]);
    let other = rev(&repo.root, "other");

    // Whether the promote goes through or is refused, the checkout now belongs to `other`.
    let result = promote_while_the_user(&repo, |root| {
        run_git_ok(root, &["switch", "-q", "other"]);
    });

    assert_eq!(rev(&repo.root, "HEAD"), other, "{result:?}");
    assert_eq!(
        run_git_ok(&repo.root, &["status", "--porcelain"]).trim(),
        "",
        "`main`'s tree was written into the checkout of `other`: {result:?}"
    );
    assert!(!repo.root.join("FEATURE.md").exists(), "{result:?}");
}

/// The daemon's half: the client can tell "nothing happened" from "the branch moved" (`gate-semantic`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_daemon_says_when_the_branch_moved_but_the_checkout_did_not() {
    let repo = repo_with_a_verified_change();
    let before = rev(&repo.root, "main");
    let daemon = Daemon::start(&repo.root).await;
    let request = PromoteApiRequest::default();
    // An editor or another Git holding the index: nothing stops the branch from moving.
    let lock = repo.root.join(".git/index.lock");
    write_file_utf8(&lock, "");

    let resp = daemon.post(ROUTE_PROMOTE, &request).await;
    let status = resp.status();
    let body: ApiErrorBody = resp.json().await.expect("ApiErrorBody");
    assert_eq!(status, StatusCode::CONFLICT, "{body:?}");
    assert_eq!(
        body.code.as_deref(),
        Some("checkout_not_synced"),
        "{body:?}"
    );
    let tip = rev(&repo.root, "main");
    assert_ne!(tip, before);

    std::fs::remove_file(&lock).expect("remove index.lock");
    run_git_ok(&repo.root, &["reset", "--hard", "-q"]);
    let again = daemon.post(ROUTE_PROMOTE, &request).await;
    let status = again.status();
    let body = again.text().await.expect("body");
    assert_ne!(status, StatusCode::OK, "promoted twice: {body}");
    assert_eq!(rev(&repo.root, "main"), tip);
    daemon.stop();
}
