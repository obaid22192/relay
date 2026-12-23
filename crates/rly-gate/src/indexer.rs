//! Tree-sitter exported-symbol & direct import-edge indexer (Rust, TS/TSX, JS, Python, Go).
//!
//! STAGE 0 STUB — public signatures are locked by the Lead; `vcs-core` implements the bodies.

use std::path::Path;

use rly_core::{FileIndex, Result, RlyError, SymbolIndexer, WorkspaceIndex};

/// Stateless Tree-sitter implementation of [`SymbolIndexer`].
#[derive(Debug, Clone, Copy, Default)]
pub struct TreeSitterIndexer;

impl TreeSitterIndexer {
    pub fn new() -> Self {
        Self
    }
}

impl SymbolIndexer for TreeSitterIndexer {
    fn index_source(&self, file_path: &str, _source: &str) -> Result<FileIndex> {
        Err(RlyError::InvalidArgument(format!(
            "TreeSitterIndexer::index_source not implemented yet ({file_path})"
        )))
    }

    fn index_file(&self, _root: &Path, _rel_path: &str) -> Result<Option<FileIndex>> {
        Ok(None)
    }

    fn index_workspace(&self, _root: &Path) -> Result<WorkspaceIndex> {
        Ok(WorkspaceIndex::default())
    }
}
