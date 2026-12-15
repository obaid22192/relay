use std::path::{Path, PathBuf};

use crate::error::Result;
use crate::traits::GitPlumbing;
use crate::types::MergeTreeOutcome;

/// Git CLI plumbing adapter using `.git/objects`, `refs/relay/*`, and private `GIT_INDEX_FILE`s.
#[derive(Debug, Clone)]
pub struct GitCliPlumbing {
    repo_root: PathBuf,
}

impl GitCliPlumbing {
    pub fn new(repo_root: impl Into<PathBuf>) -> Result<Self> {
        Ok(Self {
            repo_root: repo_root.into(),
        })
    }
}

impl GitPlumbing for GitCliPlumbing {
    fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    fn head_commit_sha(&self) -> Result<String> {
        unimplemented!("vcs-core: implement GitCliPlumbing::head_commit_sha")
    }

    fn head_tree_sha(&self) -> Result<String> {
        unimplemented!("vcs-core: implement GitCliPlumbing::head_tree_sha")
    }

    fn current_branch(&self) -> Result<String> {
        unimplemented!("vcs-core: implement GitCliPlumbing::current_branch")
    }

    fn is_working_tree_clean(&self) -> Result<bool> {
        unimplemented!("vcs-core: implement GitCliPlumbing::is_working_tree_clean")
    }

    fn resolve_ref(&self, _ref_name: &str) -> Result<Option<String>> {
        unimplemented!("vcs-core: implement GitCliPlumbing::resolve_ref")
    }

    fn update_ref(&self, _ref_name: &str, _object_sha: &str) -> Result<()> {
        unimplemented!("vcs-core: implement GitCliPlumbing::update_ref")
    }

    fn delete_ref(&self, _ref_name: &str) -> Result<()> {
        unimplemented!("vcs-core: implement GitCliPlumbing::delete_ref")
    }

    fn list_tracked_files(&self, _tree_sha: &str) -> Result<Vec<String>> {
        unimplemented!("vcs-core: implement GitCliPlumbing::list_tracked_files")
    }

    fn checkpoint_tree(
        &self,
        _workspace_id: &str,
        _work_tree: &Path,
        _state_id: &str,
    ) -> Result<String> {
        unimplemented!("vcs-core: implement GitCliPlumbing::checkpoint_tree")
    }

    fn rewind_tree(&self, _workspace_id: &str, _work_tree: &Path, _tree_sha: &str) -> Result<()> {
        unimplemented!("vcs-core: implement GitCliPlumbing::rewind_tree")
    }

    fn materialize_tree(&self, _index_id: &str, _work_tree: &Path, _tree_sha: &str) -> Result<()> {
        unimplemented!("vcs-core: implement GitCliPlumbing::materialize_tree")
    }

    fn merge_trees_in_memory(
        &self,
        _base_tree: &str,
        _ours_tree: &str,
        _theirs_tree: &str,
    ) -> Result<MergeTreeOutcome> {
        unimplemented!("vcs-core: implement GitCliPlumbing::merge_trees_in_memory")
    }

    fn commit_tree(&self, _tree_sha: &str, _parents: &[String], _message: &str) -> Result<String> {
        unimplemented!("vcs-core: implement GitCliPlumbing::commit_tree")
    }

    fn sync_head_worktree(&self, _tree_sha: &str) -> Result<()> {
        unimplemented!("vcs-core: implement GitCliPlumbing::sync_head_worktree")
    }
}
