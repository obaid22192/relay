//! Which branch a promote may move, and which checkout it has to keep in step (review S2, S3 and
//! the note on a detached `HEAD`). Owner of the code under test: `vcs-core` (`rly-gate`).

mod common;

use std::path::Path;

use common::promote::{files_of, rev, verified_repo, ws_file};
use common::{read_file_utf8, run_git, run_git_ok, run_rly, run_rly_ok, write_file_utf8};

/// `rly promote` with `args`, which must fail; returns everything it printed.
fn refused(root: &Path, args: &[&str]) -> String {
    let out = run_rly(root, &[&["promote"], args].concat());
    let text = format!("{}{}", out.stdout, out.stderr);
    assert!(!out.status.success(), "promote {args:?} succeeded:\n{text}");
    text
}

fn status(root: &Path) -> String {
    run_git_ok(root, &["status", "--porcelain"])
        .trim()
        .to_string()
}

#[cfg_attr(
    not(any(windows, target_os = "macos")),
    ignore = "needs a filesystem where `Main` and `main` are the same ref"
)]
#[test]
fn another_spelling_of_the_checked_out_branch_is_still_checked_for_uncommitted_work() {
    let repo = verified_repo();
    let before = rev(&repo.root, "main");
    let edit = "// not committed yet\n";
    write_file_utf8(&repo.root.join("src/lib.rs"), edit);

    refused(&repo.root, &["--branch", "Main"]);

    assert_eq!(rev(&repo.root, "main"), before);
    assert_eq!(read_file_utf8(&repo.root.join("src/lib.rs")), edit);
}

#[cfg_attr(
    not(any(windows, target_os = "macos")),
    ignore = "needs a filesystem where `Main` and `main` are the same ref"
)]
#[test]
fn another_spelling_of_the_checked_out_branch_still_syncs_the_checkout() {
    let repo = verified_repo();

    run_rly_ok(&repo.root, &["promote", "--branch", "Main"]);

    assert!(files_of(&repo.root, "main").contains(&"FEATURE.md".to_string()));
    assert_eq!(
        status(&repo.root),
        "",
        "`main` moved and the checkout stayed behind"
    );
    assert!(repo.root.join("FEATURE.md").exists());
}

#[test]
fn a_branch_checked_out_in_another_worktree_is_not_moved() {
    let repo = verified_repo();
    run_git_ok(&repo.root, &["branch", "release"]);
    let before = rev(&repo.root, "release");
    let elsewhere = tempfile::tempdir().expect("tempdir");
    let other = elsewhere.path().join("release-checkout");
    run_git_ok(
        &repo.root,
        &["worktree", "add", other.to_str().expect("utf-8"), "release"],
    );

    let message = refused(&repo.root, &["--branch", "release"]);

    assert!(message.contains("worktree"), "{message}");
    assert!(!message.contains("Promote conflict"), "{message}");
    assert_eq!(rev(&repo.root, "release"), before);
    assert_eq!(status(&other), "");
    // Nothing was recorded either: the work can still go where the user is.
    run_rly_ok(&repo.root, &["promote"]);
    assert!(files_of(&repo.root, "main").contains(&"FEATURE.md".to_string()));
}

#[test]
fn a_promote_from_a_detached_head_asks_for_a_branch() {
    let repo = verified_repo();
    assert!(ws_file(&repo.root, "FEATURE.md").exists());
    run_git_ok(&repo.root, &["checkout", "-q", "--detach"]);
    let main = rev(&repo.root, "main");

    let message = refused(&repo.root, &[]);

    assert!(message.contains("--branch"), "{message}");
    let stray = run_git(
        &repo.root,
        &["show-ref", "--verify", "-q", "refs/heads/HEAD"],
    );
    assert!(!stray.status.success(), "a branch named HEAD was created");
    assert_eq!(rev(&repo.root, "main"), main);
    run_rly_ok(&repo.root, &["promote", "--branch", "main"]);
    assert!(files_of(&repo.root, "main").contains(&"FEATURE.md".to_string()));
}
