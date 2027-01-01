//! A checkout that a promote could not bring up to the branch it had moved
//! (`KNOWN-LIMITS.md` 2.18): what is needed to try again is kept in the store.

use rly_core::{GitPlumbing, Result, RlyError, StateStore};
use serde::{Deserialize, Serialize};

use crate::{ancestry, promote};

const UNSYNCED_META_KEY: &str = "unsynced_checkout";

#[derive(Serialize, Deserialize)]
struct Unsynced {
    branch: String,
    /// The tree the checkout still has.
    old_tree: String,
    /// The commit the branch moved to, and its tree.
    commit: String,
    new_tree: String,
}

/// What [`sync_checkout_again`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckoutRetry {
    /// No promote left a checkout behind.
    NothingPending,
    /// The checkout of `branch` has what was promoted, `commit`, now.
    Synced { branch: String, commit: String },
    /// `branch` is the one that was left behind and is not checked out now. Switch to it and try
    /// again.
    NotCheckedOut { branch: String },
    /// `branch` has moved on since: what was kept does not fit it any more and was dropped.
    /// `git status` says what differs.
    MovedOn { branch: String },
}

fn load(store: &dyn StateStore) -> Result<Option<Unsynced>> {
    match store.get_meta(UNSYNCED_META_KEY)? {
        Some(raw) if !raw.is_empty() => Ok(Some(serde_json::from_str(&raw)?)),
        _ => Ok(None),
    }
}

fn forget(store: &dyn StateStore) -> Result<()> {
    store.set_meta(UNSYNCED_META_KEY, "")
}

/// The checkout of `branch` was left at `old_tree` (`None`: it had no commit yet) while the branch
/// moved to `commit`.
pub(crate) fn keep(
    store: &dyn StateStore,
    branch: &str,
    old_tree: Option<&str>,
    commit: &str,
    new_tree: &str,
) -> Result<()> {
    // From an empty tree, Git takes no file that is there for its own.
    let old_tree = old_tree.unwrap_or_else(|| promote::empty_tree(new_tree));
    let record = Unsynced {
        branch: branch.to_string(),
        old_tree: old_tree.to_string(),
        commit: commit.to_string(),
        new_tree: new_tree.to_string(),
    };
    store.set_meta(UNSYNCED_META_KEY, &serde_json::to_string(&record)?)
}

/// A promote brought the checkout of `branch` up to date.
pub(crate) fn synced(store: &dyn StateStore, branch: &str) -> Result<()> {
    if load(store)?.is_some_and(|record| record.branch == branch) {
        forget(store)?;
    }
    Ok(())
}

/// `true` while a promote's checkout is still to be brought up to date.
pub(crate) fn is_pending(store: &dyn StateStore) -> bool {
    load(store).is_ok_and(|record| record.is_some())
}

/// Bring the checkout up to what an earlier promote moved the checked-out branch to, when that
/// promote could not ([`RlyError::CheckoutNotSynced`]): `rly sync`, and the next promote. The
/// caller holds whatever lock keeps other promotes out.
///
/// A file with edits of its own is never overwritten: then this fails with
/// [`RlyError::CheckoutNotSynced`] again and can be called again later.
pub fn sync_checkout_again(store: &dyn StateStore, git: &dyn GitPlumbing) -> Result<CheckoutRetry> {
    let Some(record) = load(store)? else {
        return Ok(CheckoutRetry::NothingPending);
    };
    let branch = record.branch.clone();
    let ignore_case = ancestry::ignores_case(git.repo_root())?;
    if !ancestry::same_branch(&git.current_branch()?, &branch, ignore_case) {
        return Ok(CheckoutRetry::NotCheckedOut { branch });
    }
    // Applied beside later commits, it would bring back what they took out.
    if git.head_commit_sha()? != record.commit {
        forget(store)?;
        return Ok(CheckoutRetry::MovedOn { branch });
    }
    git.sync_head_worktree_from(&record.old_tree, &record.new_tree)
        .map_err(|cause| {
            RlyError::CheckoutNotSynced(format!(
                "the working tree of `{branch}` is still not at `{}` ({cause}). Copy your own \
                 edits of the files the promote changed aside, `git restore <files>`, then run \
                 `rly sync` again",
                record.commit
            ))
        })?;
    forget(store)?;
    Ok(CheckoutRetry::Synced {
        branch,
        commit: record.commit,
    })
}
