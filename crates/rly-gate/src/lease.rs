//! Tier-1 heuristic Soft-Lease Engine: turns symbol-level changes into `SemanticLease`s and
//! detects direct symbol/file + 1-hop import-coupled collisions for prospective edits.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use rly_core::{
    format_semantic_alert, new_ulid, normalize_rel_path, now_ms, FileIndex, ImportEdge,
    LeaseCollision, LeaseCollisionKind, Result, RlyError, SemanticLease, StateStore, SymbolDef,
    SymbolIndexer, WorkspaceRecord, FILE_LEASE_SYMBOL,
};

use crate::indexer::TreeSitterIndexer;

#[cfg(test)]
#[path = "lease_tests.rs"]
mod tests;

/// Soft leases are advisory: collisions produce `SEMANTIC ALERT` text, never hard locks.
pub struct SoftLeaseEngine {
    store: Arc<dyn StateStore>,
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
    pub fn changed_symbols(
        base: Option<&FileIndex>,
        current: Option<&FileIndex>,
    ) -> Vec<SymbolDef> {
        match (base, current) {
            (None, None) => Vec::new(),
            (None, Some(cur)) => dedup_symbols_by_name(&cur.symbols),
            (Some(b), None) => dedup_symbols_by_name(&b.symbols),
            (Some(b), Some(cur)) => {
                let base_by_name = group_symbols_by_name(&b.symbols);
                let cur_by_name = group_symbols_by_name(&cur.symbols);

                let mut out = Vec::new();
                let mut seen_cur: HashSet<&str> = HashSet::new();

                for sym in &cur.symbols {
                    if !seen_cur.insert(sym.name.as_str()) {
                        continue;
                    }
                    let cur_defs = &cur_by_name[sym.name.as_str()];
                    match base_by_name.get(sym.name.as_str()) {
                        None => out.push((*cur_defs[0]).clone()),
                        Some(base_defs) => {
                            if !symbol_groups_equal(base_defs, cur_defs) {
                                // Prefer the first definition in `cur_defs` whose hash differs.
                                let rep = cur_defs
                                    .iter()
                                    .find(|c| {
                                        !base_defs.iter().any(|bd| {
                                            bd.kind == c.kind && bd.content_hash == c.content_hash
                                        })
                                    })
                                    .copied()
                                    .unwrap_or(cur_defs[0]);
                                out.push(rep.clone());
                            }
                        }
                    }
                }

                let mut seen_base: HashSet<&str> = HashSet::new();
                for sym in &b.symbols {
                    if !seen_base.insert(sym.name.as_str()) {
                        continue;
                    }
                    if !cur_by_name.contains_key(sym.name.as_str()) {
                        out.push(sym.clone());
                    }
                }

                out
            }
        }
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
        workspace: &WorkspaceRecord,
        rel_path: &str,
        base_source: Option<&str>,
        current_source: Option<&str>,
    ) -> Result<Vec<SemanticLease>> {
        let norm_path = normalize_rel_path(rel_path);
        let base_norm = base_source.map(normalize_line_endings);
        let curr_norm = current_source.map(normalize_line_endings);

        if base_norm == curr_norm {
            self.store
                .replace_semantic_leases(&workspace.id, &norm_path, &[])?;
            return Ok(Vec::new());
        }

        let existing: HashMap<String, (String, u64)> = self
            .store
            .list_semantic_leases()?
            .into_iter()
            .filter(|l| {
                l.workspace_id == workspace.id
                    && same_rel_path(&normalize_rel_path(&l.file_path), &norm_path)
            })
            .map(|l| (l.symbol_name, (l.id, l.acquired_at_ms)))
            .collect();

        let leases = if self.indexer.supports(&norm_path) {
            let base_idx = match base_source {
                Some(src) => index_source_or_none(self.indexer.as_ref(), &norm_path, src)?,
                None => None,
            };
            let curr_idx = match current_source {
                Some(src) => index_source_or_none(self.indexer.as_ref(), &norm_path, src)?,
                None => None,
            };
            let changed = Self::changed_symbols(base_idx.as_ref(), curr_idx.as_ref());
            if changed.is_empty() {
                vec![make_lease(
                    workspace,
                    &norm_path,
                    FILE_LEASE_SYMBOL.to_string(),
                    String::new(),
                    &existing,
                )]
            } else {
                changed
                    .into_iter()
                    .map(|sym| {
                        make_lease(
                            workspace,
                            &norm_path,
                            sym.name,
                            sym.kind.as_str().to_string(),
                            &existing,
                        )
                    })
                    .collect()
            }
        } else {
            vec![make_lease(
                workspace,
                &norm_path,
                FILE_LEASE_SYMBOL.to_string(),
                String::new(),
                &existing,
            )]
        };

        self.store
            .replace_semantic_leases(&workspace.id, &norm_path, &leases)?;
        Ok(leases)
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
        editor_agent_id: &str,
        editor_root: &Path,
        rel_path: &str,
        symbols: &[String],
    ) -> Result<Vec<LeaseCollision>> {
        let raw_target = normalize_rel_path(rel_path);
        let target_file = crate::indexer::canonicalize_existing_rel(editor_root, &raw_target)
            .unwrap_or(raw_target);
        let all_leases = self.store.list_semantic_leases()?;
        let other_leases: Vec<SemanticLease> = all_leases
            .into_iter()
            .filter(|l| l.agent_id != editor_agent_id)
            .collect();

        if other_leases.is_empty() {
            return Ok(Vec::new());
        }

        let symbol_set: HashSet<&str> = symbols.iter().map(String::as_str).collect();
        let mut seen_lease_ids: HashSet<String> = HashSet::new();
        let mut collisions = Vec::new();

        // 1. DirectSymbol collisions on `target_file`.
        if !symbol_set.is_empty() {
            for lease in &other_leases {
                let lease_file = normalize_rel_path(&lease.file_path);
                if same_rel_path(&lease_file, &target_file)
                    && lease.symbol_name != FILE_LEASE_SYMBOL
                    && symbol_set.contains(lease.symbol_name.as_str())
                    && seen_lease_ids.insert(lease.id.clone())
                {
                    collisions.push(build_collision(
                        LeaseCollisionKind::DirectSymbol,
                        lease,
                        &lease_file,
                        &target_file,
                        None,
                    ));
                }
            }
        }

        // 2. SameFile collisions on `target_file`.
        for lease in &other_leases {
            let lease_file = normalize_rel_path(&lease.file_path);
            if same_rel_path(&lease_file, &target_file) && seen_lease_ids.insert(lease.id.clone()) {
                collisions.push(build_collision(
                    LeaseCollisionKind::SameFile,
                    lease,
                    &lease_file,
                    &target_file,
                    None,
                ));
            }
        }

        // 3. ImportCoupled collisions via direct imports of `target_file`.
        if let Some(file_idx) = self.indexer.index_file(editor_root, &target_file)? {
            for edge in &file_idx.imports {
                if edge.resolved_files.is_empty() {
                    continue;
                }
                let resolved_norm: Vec<String> = edge
                    .resolved_files
                    .iter()
                    .map(|f| normalize_rel_path(f))
                    .collect();

                for lease in &other_leases {
                    if seen_lease_ids.contains(&lease.id) {
                        continue;
                    }
                    let lease_file = normalize_rel_path(&lease.file_path);
                    if resolved_norm
                        .iter()
                        .any(|rf| same_rel_path(rf, &lease_file))
                        && import_edge_matches_lease(edge, lease)
                        && seen_lease_ids.insert(lease.id.clone())
                    {
                        collisions.push(build_collision(
                            LeaseCollisionKind::ImportCoupled,
                            lease,
                            &lease_file,
                            &target_file,
                            Some(edge.clone()),
                        ));
                    }
                }
            }
        }

        Ok(collisions)
    }

    /// Other agents' prospective collisions caused by `workspace`'s leases on `rel_path`:
    /// for every *other* active workspace root in `others` (`(workspace, root)`), report a
    /// collision when that workspace holds leases on `rel_path` (SameFile) or on a file that
    /// imports / is imported by `rel_path` (ImportCoupled). `LeaseCollision::lease` is the
    /// lease held by `workspace`; `target_file` is the other workspace's coupled file.
    /// Used by the watcher to push `#ast-alerts` proactively when a lease is acquired.
    pub fn coupled_workspaces(
        &self,
        workspace: &WorkspaceRecord,
        rel_path: &str,
        others: &[(WorkspaceRecord, std::path::PathBuf)],
    ) -> Result<Vec<(WorkspaceRecord, LeaseCollision)>> {
        let norm_path = normalize_rel_path(rel_path);
        let all_leases = self.store.list_semantic_leases()?;

        let holder_leases: Vec<&SemanticLease> = all_leases
            .iter()
            .filter(|l| {
                l.workspace_id == workspace.id
                    && same_rel_path(&normalize_rel_path(&l.file_path), &norm_path)
            })
            .collect();

        if holder_leases.is_empty() || others.is_empty() {
            return Ok(Vec::new());
        }

        // Index `norm_path` from the holder's own workspace root (returns `Ok(None)` if absent).
        let holder_file_idx = self.indexer.index_file(&workspace.path, &norm_path)?;

        let mut results = Vec::new();

        for (other_ws, other_root) in others {
            if other_ws.id == workspace.id || other_ws.agent_id == workspace.agent_id {
                continue;
            }

            let mut other_by_file: BTreeMap<String, Vec<&SemanticLease>> = BTreeMap::new();
            for lease in &all_leases {
                if lease.workspace_id == other_ws.id {
                    other_by_file
                        .entry(normalize_rel_path(&lease.file_path))
                        .or_default()
                        .push(lease);
                }
            }

            if other_by_file.is_empty() {
                continue;
            }

            let mut fallback_rel_idx: Option<Option<FileIndex>> = None;

            for (other_file, other_file_leases) in &other_by_file {
                if same_rel_path(other_file, &norm_path) {
                    for h_lease in &holder_leases {
                        results.push((
                            other_ws.clone(),
                            build_collision(
                                LeaseCollisionKind::SameFile,
                                h_lease,
                                &norm_path,
                                other_file,
                                None,
                            ),
                        ));
                    }
                    continue;
                }

                let mut emitted_holder_ids: HashSet<&str> = HashSet::new();

                // Direction 1: `other_file` (in `other_root`) directly imports `norm_path`.
                if let Some(other_idx) = self.indexer.index_file(other_root, other_file)? {
                    for edge in &other_idx.imports {
                        if !edge
                            .resolved_files
                            .iter()
                            .any(|rf| same_rel_path(&normalize_rel_path(rf), &norm_path))
                        {
                            continue;
                        }
                        for h_lease in &holder_leases {
                            if import_edge_matches_lease(edge, h_lease)
                                && emitted_holder_ids.insert(h_lease.id.as_str())
                            {
                                results.push((
                                    other_ws.clone(),
                                    build_collision(
                                        LeaseCollisionKind::ImportCoupled,
                                        h_lease,
                                        &norm_path,
                                        other_file,
                                        Some(edge.clone()),
                                    ),
                                ));
                            }
                        }
                    }
                }

                // Direction 2: `norm_path` directly imports `other_file`.
                let rel_idx_opt = match &holder_file_idx {
                    Some(idx) => Some(idx),
                    None => {
                        if fallback_rel_idx.is_none() {
                            fallback_rel_idx =
                                Some(self.indexer.index_file(other_root, &norm_path)?);
                        }
                        fallback_rel_idx.as_ref().and_then(Option::as_ref)
                    }
                };

                if let Some(rel_idx) = rel_idx_opt {
                    let matching_edge = rel_idx.imports.iter().find(|edge| {
                        edge.resolved_files
                            .iter()
                            .any(|rf| same_rel_path(&normalize_rel_path(rf), other_file))
                            && other_file_leases
                                .iter()
                                .any(|ol| import_edge_matches_lease(edge, ol))
                    });

                    if let Some(edge) = matching_edge {
                        for h_lease in &holder_leases {
                            if emitted_holder_ids.insert(h_lease.id.as_str()) {
                                results.push((
                                    other_ws.clone(),
                                    build_collision(
                                        LeaseCollisionKind::ImportCoupled,
                                        h_lease,
                                        &norm_path,
                                        other_file,
                                        Some(edge.clone()),
                                    ),
                                ));
                            }
                        }
                    }
                }
            }
        }

        Ok(results)
    }

    pub fn list_leases(&self) -> Result<Vec<SemanticLease>> {
        self.store.list_semantic_leases()
    }

    /// Release every lease held by `workspace_id` (e.g. after `VERIFIED_INTEGRATED`).
    pub fn release_workspace(&self, workspace_id: &str) -> Result<usize> {
        self.store.delete_semantic_leases(workspace_id, None)
    }
}

fn same_rel_path(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

fn normalize_line_endings(text: &str) -> String {
    text.replace("\r\n", "\n")
}

fn index_source_or_none(
    indexer: &dyn SymbolIndexer,
    file_path: &str,
    source: &str,
) -> Result<Option<FileIndex>> {
    match indexer.index_source(file_path, source) {
        Ok(idx) => Ok(Some(idx)),
        Err(RlyError::InvalidArgument(_)) => Ok(None),
        Err(err) => Err(err),
    }
}

fn dedup_symbols_by_name(symbols: &[SymbolDef]) -> Vec<SymbolDef> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut out = Vec::with_capacity(symbols.len());
    for sym in symbols {
        if seen.insert(sym.name.as_str()) {
            out.push(sym.clone());
        }
    }
    out
}

fn group_symbols_by_name(symbols: &[SymbolDef]) -> HashMap<&str, Vec<&SymbolDef>> {
    let mut map: HashMap<&str, Vec<&SymbolDef>> = HashMap::new();
    for sym in symbols {
        map.entry(sym.name.as_str()).or_default().push(sym);
    }
    map
}

fn symbol_groups_equal(base: &[&SymbolDef], cur: &[&SymbolDef]) -> bool {
    if base.len() != cur.len() {
        return false;
    }
    base.iter()
        .zip(cur.iter())
        .all(|(b, c)| b.kind == c.kind && b.content_hash == c.content_hash)
}

fn make_lease(
    workspace: &WorkspaceRecord,
    norm_path: &str,
    symbol_name: String,
    symbol_kind: String,
    existing: &HashMap<String, (String, u64)>,
) -> SemanticLease {
    let (id, acquired_at_ms) = match existing.get(&symbol_name) {
        Some((old_id, old_ts)) => (old_id.clone(), *old_ts),
        None => (new_ulid(), now_ms()),
    };
    SemanticLease {
        id,
        workspace_id: workspace.id.clone(),
        agent_id: workspace.agent_id.clone(),
        file_path: norm_path.to_string(),
        symbol_name,
        symbol_kind,
        acquired_at_ms,
    }
}

fn import_edge_matches_lease(edge: &ImportEdge, lease: &SemanticLease) -> bool {
    if edge.imported_names.is_empty() || lease.symbol_name == FILE_LEASE_SYMBOL {
        return true;
    }
    edge.imported_names.iter().any(|name| {
        lease.symbol_name == *name
            || lease
                .symbol_name
                .strip_prefix(name.as_str())
                .is_some_and(|rest| rest.starts_with("::") || rest.starts_with('.'))
    })
}

fn build_collision(
    kind: LeaseCollisionKind,
    lease: &SemanticLease,
    lease_file: &str,
    target_file: &str,
    via_import: Option<ImportEdge>,
) -> LeaseCollision {
    LeaseCollision {
        kind,
        lease: lease.clone(),
        target_file: target_file.to_string(),
        via_import,
        message: format_semantic_alert(&lease.agent_id, &lease.symbol_name, lease_file),
    }
}
