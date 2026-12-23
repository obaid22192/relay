//! Tier-1 heuristic Soft-Lease Engine: turns symbol-level changes into `SemanticLease`s and
//! detects direct symbol/file + 1-hop import-coupled collisions for prospective edits.
//!
//! STAGE 0 STUB — public signatures are locked by the Lead; `vcs-core` implements the bodies.

use std::path::Path;
use std::sync::Arc;

use rly_core::{
    FileIndex, LeaseCollision, Result, SemanticLease, StateStore, SymbolDef, SymbolIndexer,
    WorkspaceRecord,
};

use crate::indexer::TreeSitterIndexer;

/// Soft leases are advisory: collisions produce `SEMANTIC ALERT` text, never hard locks.
pub struct SoftLeaseEngine {
    #[allow(dead_code)]
    store: Arc<dyn StateStore>,
    #[allow(dead_code)]
    indexer: Arc<dyn SymbolIndexer>,
}

impl SoftLeaseEngine {
    /// Engine backed by [`TreeSitterIndexer`].
    pub fn new(store: Arc<dyn StateStore>) -> Self {
        Self::with_indexer(store, Arc::new(TreeSitterIndexer::new()))
    }

    pub fn with_indexer(store: Arc<dyn StateStore>, indexer: Arc<dyn SymbolIndexer>) -> Self {
        Self { store, indexer }
    }

    pub fn indexer(&self) -> &Arc<dyn SymbolIndexer> {
        &self.indexer
    }

    /// Symbols of `current` that were added or whose `content_hash` differs from `base`, plus
    /// symbols of `base` that were removed (returned with their base definition).
    /// With `base = None` every symbol of `current` counts as changed.
    pub fn changed_symbols(_base: Option<&FileIndex>, _current: Option<&FileIndex>) -> Vec<SymbolDef> {
        Vec::new()
    }

    /// Recompute the leases `workspace` holds on `rel_path` from the file's base vs current
    /// source text and atomically replace them in the store
    /// (`StateStore::replace_semantic_leases`). `None` source = file absent on that side.
    ///
    /// - Supported language: one lease per changed symbol (`symbol_kind` = `SymbolKind::as_str`).
    /// - Unsupported language / no symbol-level change but different text: one whole-file lease
    ///   (`symbol_name = FILE_LEASE_SYMBOL`).
    /// - Identical text: leases on the file are released (returns empty).
    ///
    /// Existing lease ids/`acquired_at_ms` are preserved for symbols that stay leased.
    pub fn record_file_change(
        &self,
        _workspace: &WorkspaceRecord,
        _rel_path: &str,
        _base_source: Option<&str>,
        _current_source: Option<&str>,
    ) -> Result<Vec<SemanticLease>> {
        Ok(Vec::new())
    }

    /// Collisions for `editor_agent_id` preparing to edit `rel_path` inside `editor_root`
    /// (its workspace directory). Leases held by `editor_agent_id` itself never collide.
    ///
    /// - `DirectSymbol`: another agent leases a symbol in `rel_path` named in `symbols`.
    /// - `SameFile`: another agent holds any other lease on `rel_path`.
    /// - `ImportCoupled`: `rel_path` (indexed from `editor_root`) directly imports a file on
    ///   which another agent holds a lease; when the edge lists `imported_names`, only leases
    ///   on those names (or whole-file leases) collide.
    ///
    /// Each collision carries `format_semantic_alert(holder, symbol, lease_file)` as `message`.
    /// Results are de-duplicated per lease and ordered DirectSymbol, SameFile, ImportCoupled.
    pub fn check_edit(
        &self,
        _editor_agent_id: &str,
        _editor_root: &Path,
        _rel_path: &str,
        _symbols: &[String],
    ) -> Result<Vec<LeaseCollision>> {
        Ok(Vec::new())
    }

    /// Other agents' prospective collisions caused by `workspace`'s leases on `rel_path`:
    /// for every *other* active workspace root in `others` (`(workspace, root)`), report a
    /// collision when that workspace holds leases on `rel_path` (SameFile) or on a file that
    /// imports / is imported by `rel_path` (ImportCoupled). `LeaseCollision::lease` is the
    /// lease held by `workspace`; `target_file` is the other workspace's coupled file.
    /// Used by the watcher to push `#ast-alerts` proactively when a lease is acquired.
    pub fn coupled_workspaces(
        &self,
        _workspace: &WorkspaceRecord,
        _rel_path: &str,
        _others: &[(WorkspaceRecord, std::path::PathBuf)],
    ) -> Result<Vec<(WorkspaceRecord, LeaseCollision)>> {
        Ok(Vec::new())
    }

    pub fn list_leases(&self) -> Result<Vec<SemanticLease>> {
        self.store.list_semantic_leases()
    }

    /// Release every lease held by `workspace_id` (e.g. after `VERIFIED_INTEGRATED`).
    pub fn release_workspace(&self, workspace_id: &str) -> Result<usize> {
        self.store.delete_semantic_leases(workspace_id, None)
    }
}
