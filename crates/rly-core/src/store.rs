use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use rusqlite::{params, Connection, ErrorCode, OptionalExtension, Row};

use crate::api::CHANNEL_TEAM_DECISIONS;
use crate::error::{Result, RlyError};
use crate::runtime::{ComputeEvent, HandoffTrigger};
use crate::semantic::SemanticAlert;
use crate::traits::StateStore;
use crate::types::{
    AgentMessage, AgentRole, ComputeProfile, HandoffBrief, SemanticLease, StateNode, SymbolRef,
    VerificationReport, VerificationRunRecord, VerificationState, WorkspaceDriverKind,
    WorkspaceRecord, WorkspaceStatus,
};

const SCHEMA_VERSION: &str = "4";

const MIGRATIONS_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS workspaces (
    id            TEXT PRIMARY KEY,
    name          TEXT NOT NULL UNIQUE,
    path          TEXT NOT NULL,
    agent_id      TEXT NOT NULL,
    role          TEXT NOT NULL,
    compute_json  TEXT NOT NULL,
    base_tree_sha TEXT NOT NULL,
    head_state_id TEXT,
    port_offset   INTEGER NOT NULL,
    driver_kind   TEXT NOT NULL,
    status        TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_workspaces_created
    ON workspaces (created_at_ms ASC, id ASC);

CREATE TABLE IF NOT EXISTS state_nodes (
    id                   TEXT PRIMARY KEY,
    git_tree_sha         TEXT NOT NULL,
    parents_json         TEXT NOT NULL,
    workspace_id         TEXT NOT NULL,
    agent_id             TEXT NOT NULL,
    role                 TEXT NOT NULL,
    compute_json         TEXT NOT NULL,
    timestamp_ms         INTEGER NOT NULL,
    intent               TEXT NOT NULL,
    handoff_id           TEXT,
    ready_for_gate       INTEGER NOT NULL DEFAULT 0,
    touched_symbols_json TEXT NOT NULL,
    verification_status  TEXT NOT NULL,
    verification_json    TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_state_nodes_order
    ON state_nodes (timestamp_ms ASC, id ASC);

CREATE INDEX IF NOT EXISTS idx_state_nodes_workspace
    ON state_nodes (workspace_id, timestamp_ms ASC, id ASC);

CREATE INDEX IF NOT EXISTS idx_state_nodes_ready
    ON state_nodes (ready_for_gate, verification_status, timestamp_ms ASC, id ASC);

CREATE TABLE IF NOT EXISTS handoff_briefs (
    id                     TEXT PRIMARY KEY,
    agent_id               TEXT NOT NULL,
    anchored_state_id      TEXT NOT NULL,
    pinned_objective       TEXT NOT NULL,
    verified_progress_json TEXT NOT NULL,
    pinned_decisions_json  TEXT NOT NULL,
    ruled_out_paths_json   TEXT NOT NULL,
    next_actions_json      TEXT NOT NULL,
    token_count            INTEGER NOT NULL,
    FOREIGN KEY (anchored_state_id) REFERENCES state_nodes(id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_handoff_briefs_agent
    ON handoff_briefs (agent_id, id ASC);

CREATE TABLE IF NOT EXISTS bus_messages (
    id            TEXT PRIMARY KEY,
    channel       TEXT NOT NULL,
    from_agent    TEXT NOT NULL,
    state_node_id TEXT NOT NULL,
    pinned        INTEGER NOT NULL DEFAULT 0,
    body          TEXT NOT NULL,
    timestamp_ms  INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_bus_messages_channel
    ON bus_messages (channel, timestamp_ms ASC, id ASC);

CREATE INDEX IF NOT EXISTS idx_bus_messages_order
    ON bus_messages (timestamp_ms ASC, id ASC);

CREATE TABLE IF NOT EXISTS semantic_leases (
    id             TEXT PRIMARY KEY,
    workspace_id   TEXT NOT NULL,
    agent_id       TEXT NOT NULL,
    file_path      TEXT NOT NULL,
    symbol_name    TEXT NOT NULL,
    acquired_at_ms INTEGER NOT NULL,
    UNIQUE (workspace_id, file_path, symbol_name)
);

CREATE INDEX IF NOT EXISTS idx_semantic_leases_symbol
    ON semantic_leases (file_path, symbol_name);

CREATE TABLE IF NOT EXISTS verification_runs (
    id              TEXT PRIMARY KEY,
    state_node_id   TEXT NOT NULL,
    workspace_id    TEXT NOT NULL,
    base_tree_sha   TEXT NOT NULL,
    merged_tree_sha TEXT,
    status          TEXT NOT NULL,
    report_json     TEXT NOT NULL,
    timestamp_ms    INTEGER NOT NULL,
    FOREIGN KEY (state_node_id) REFERENCES state_nodes(id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_verification_runs_state
    ON verification_runs (state_node_id, timestamp_ms ASC, id ASC);

CREATE TABLE IF NOT EXISTS compute_events (
    id                TEXT PRIMARY KEY,
    agent_id          TEXT NOT NULL,
    workspace_id      TEXT NOT NULL,
    from_compute_json TEXT NOT NULL,
    to_compute_json   TEXT NOT NULL,
    trigger           TEXT NOT NULL,
    handoff_id        TEXT,
    state_node_id     TEXT NOT NULL,
    timestamp_ms      INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_compute_events_agent
    ON compute_events (agent_id, timestamp_ms ASC, id ASC);

CREATE TABLE IF NOT EXISTS semantic_alerts (
    id              TEXT PRIMARY KEY,
    target_agent_id TEXT NOT NULL,
    alert_json      TEXT NOT NULL,
    timestamp_ms    INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_semantic_alerts_target
    ON semantic_alerts (target_agent_id, timestamp_ms ASC, id ASC);

CREATE TABLE IF NOT EXISTS daemon_state (
    namespace     TEXT NOT NULL,
    key           TEXT NOT NULL,
    value_json    TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (namespace, key)
);
"#;

pub struct SqliteStateStore {
    conn: Mutex<Connection>,
}

impl SqliteStateStore {
    pub fn open(db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(db_path)?;
        Self::initialize(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::initialize(conn)
    }

    fn initialize(mut conn: Connection) -> Result<Self> {
        conn.busy_timeout(Duration::from_millis(5000))?;
        // Enable WAL mode (on :memory: SQLite returns "memory", which is expected).
        let _journal_mode: String =
            conn.query_row("PRAGMA journal_mode = WAL;", [], |row| row.get(0))?;
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;\n\
             PRAGMA busy_timeout = 5000;\n\
             PRAGMA synchronous = NORMAL;",
        )?;

        // Take the write lock up front. A deferred transaction that reads the schema and
        // then writes fails with "database is locked" at once when another connection wrote in
        // between (SQLite cannot upgrade the stale read), and the busy timeout does not apply.
        // Every `rly` command opens the store while `rlyd` writes to it.
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute_batch(MIGRATIONS_SQL)?;
        // Schema v3: `semantic_leases.symbol_kind` (idempotent for v1/v2 databases).
        let has_symbol_kind = {
            let mut stmt = tx.prepare("PRAGMA table_info(semantic_leases)")?;
            let names = stmt
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<rusqlite::Result<Vec<String>>>()?;
            names.iter().any(|n| n == "symbol_kind")
        };
        if !has_symbol_kind {
            tx.execute_batch(
                "ALTER TABLE semantic_leases ADD COLUMN symbol_kind TEXT NOT NULL DEFAULT '';",
            )?;
        }
        tx.execute(
            "INSERT INTO meta (key, value) VALUES ('schema_version', ?1) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![SCHEMA_VERSION],
        )?;
        tx.commit()?;

        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn lock_conn(&self) -> Result<MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| RlyError::Config("SQLite connection mutex poisoned".to_string()))
    }

    /// Inspect current SQLite journal mode (useful for diagnostics and tests).
    pub fn journal_mode(&self) -> Result<String> {
        let conn = self.lock_conn()?;
        let mode: String = conn.query_row("PRAGMA journal_mode;", [], |r| r.get(0))?;
        Ok(mode)
    }

    /// Inspect whether SQLite foreign key enforcement is active.
    pub fn foreign_keys_enabled(&self) -> Result<bool> {
        let conn = self.lock_conn()?;
        let enabled: i64 = conn.query_row("PRAGMA foreign_keys;", [], |r| r.get(0))?;
        Ok(enabled != 0)
    }
}

const INSERT_LEASE_SQL: &str = "INSERT OR REPLACE INTO semantic_leases ( \
        id, workspace_id, agent_id, file_path, symbol_name, acquired_at_ms, symbol_kind \
     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)";

fn lease_params(lease: &SemanticLease) -> (&str, &str, &str, &str, &str, i64, &str) {
    (
        lease.id.as_str(),
        lease.workspace_id.as_str(),
        lease.agent_id.as_str(),
        lease.file_path.as_str(),
        lease.symbol_name.as_str(),
        lease.acquired_at_ms as i64,
        lease.symbol_kind.as_str(),
    )
}

impl SqliteStateStore {
    fn list_semantic_alerts_all(
        &self,
        conn: &Connection,
        target_agent_id: Option<&str>,
    ) -> Result<Vec<SemanticAlert>> {
        let mut stmt = conn.prepare(
            "SELECT alert_json FROM semantic_alerts \
             WHERE (?1 IS NULL OR target_agent_id = ?1) \
             ORDER BY timestamp_ms ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![target_agent_id], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(serde_json::from_str::<SemanticAlert>(&row?)?);
        }
        Ok(out)
    }
}

fn verification_status_key(state: &VerificationState) -> &'static str {
    match state {
        VerificationState::Unverified => "unverified",
        VerificationState::Queued => "queued",
        VerificationState::Integrated(_) => "integrated",
        VerificationState::Conflict(_) => "conflict",
        VerificationState::Failed(_) => "failed",
    }
}

fn row_to_workspace(row: &Row<'_>) -> rusqlite::Result<Result<WorkspaceRecord>> {
    let id: String = row.get(0)?;
    let name: String = row.get(1)?;
    let path_str: String = row.get(2)?;
    let agent_id: String = row.get(3)?;
    let role_str: String = row.get(4)?;
    let compute_json: String = row.get(5)?;
    let base_tree_sha: String = row.get(6)?;
    let head_state_id: Option<String> = row.get(7)?;
    let port_offset_raw: i64 = row.get(8)?;
    let driver_kind_str: String = row.get(9)?;
    let status_str: String = row.get(10)?;
    let created_at_raw: i64 = row.get(11)?;

    let parsed = (|| -> Result<WorkspaceRecord> {
        let role = AgentRole::from_str(&role_str)?;
        let compute: ComputeProfile = serde_json::from_str(&compute_json)?;
        let port_offset = u16::try_from(port_offset_raw).map_err(|_| {
            RlyError::Config(format!("invalid workspace port_offset: {port_offset_raw}"))
        })?;
        let driver_kind = WorkspaceDriverKind::from_str(&driver_kind_str)?;
        let status = WorkspaceStatus::from_str(&status_str)?;
        Ok(WorkspaceRecord {
            id,
            name,
            path: PathBuf::from(path_str),
            agent_id,
            role,
            compute,
            base_tree_sha,
            head_state_id,
            port_offset,
            driver_kind,
            status,
            created_at_ms: created_at_raw.max(0) as u64,
        })
    })();

    Ok(parsed)
}

/// How many of the ids that a prefix matches the error names.
const AMBIGUOUS_IDS_SHOWN: usize = 5;

/// The error for `prefix`, which starts every id in `ids` (in order; one more than
/// [`AMBIGUOUS_IDS_SHOWN`] says that there are more). It names the ids, so the next try can be
/// right: ids made in one millisecond differ only near their end.
pub fn ambiguous_state_node<'a>(prefix: &str, ids: impl Iterator<Item = &'a str>) -> RlyError {
    let ids: Vec<&str> = ids.collect();
    let shown = ids.len().min(AMBIGUOUS_IDS_SHOWN);
    let more = if ids.len() > shown { ", and more" } else { "" };
    RlyError::AmbiguousStateNode(format!(
        "`{prefix}` is the start of more than one id: {}{more}. Give more of the id",
        ids[..shown].join(", ")
    ))
}

fn row_to_state_node(row: &Row<'_>) -> rusqlite::Result<Result<StateNode>> {
    let id: String = row.get(0)?;
    let git_tree_sha: String = row.get(1)?;
    let parents_json: String = row.get(2)?;
    let workspace_id: String = row.get(3)?;
    let agent_id: String = row.get(4)?;
    let role_str: String = row.get(5)?;
    let compute_json: String = row.get(6)?;
    let timestamp_raw: i64 = row.get(7)?;
    let intent: String = row.get(8)?;
    let handoff_id: Option<String> = row.get(9)?;
    let ready_for_gate_raw: i64 = row.get(10)?;
    let touched_symbols_json: String = row.get(11)?;
    let verification_json: String = row.get(12)?;

    let parsed = (|| -> Result<StateNode> {
        let parents: Vec<String> = serde_json::from_str(&parents_json)?;
        let role = AgentRole::from_str(&role_str)?;
        let compute: ComputeProfile = serde_json::from_str(&compute_json)?;
        let touched_symbols: Vec<SymbolRef> = serde_json::from_str(&touched_symbols_json)?;
        let verification: VerificationState = serde_json::from_str(&verification_json)?;
        Ok(StateNode {
            id,
            git_tree_sha,
            parents,
            workspace_id,
            agent_id,
            role,
            compute,
            timestamp_ms: timestamp_raw.max(0) as u64,
            intent,
            handoff_id,
            ready_for_gate: ready_for_gate_raw != 0,
            touched_symbols,
            verification,
        })
    })();

    Ok(parsed)
}

fn row_to_verification_run(row: &Row<'_>) -> rusqlite::Result<Result<VerificationRunRecord>> {
    let id: String = row.get(0)?;
    let state_node_id: String = row.get(1)?;
    let workspace_id: String = row.get(2)?;
    let base_tree_sha: String = row.get(3)?;
    let merged_tree_sha: Option<String> = row.get(4)?;
    let status: String = row.get(5)?;
    let report_json: String = row.get(6)?;
    let timestamp_raw: i64 = row.get(7)?;

    let parsed = (|| -> Result<VerificationRunRecord> {
        let report: VerificationReport = serde_json::from_str(&report_json)?;
        Ok(VerificationRunRecord {
            id,
            state_node_id,
            workspace_id,
            base_tree_sha,
            merged_tree_sha,
            status,
            report,
            timestamp_ms: timestamp_raw.max(0) as u64,
        })
    })();

    Ok(parsed)
}

fn row_to_handoff_brief(row: &Row<'_>) -> rusqlite::Result<Result<HandoffBrief>> {
    let id: String = row.get(0)?;
    let agent_id: String = row.get(1)?;
    let anchored_state_id: String = row.get(2)?;
    let pinned_objective: String = row.get(3)?;
    let verified_progress_json: String = row.get(4)?;
    let pinned_decisions_json: String = row.get(5)?;
    let ruled_out_paths_json: String = row.get(6)?;
    let next_actions_json: String = row.get(7)?;
    let token_count_raw: i64 = row.get(8)?;

    let parsed = (|| -> Result<HandoffBrief> {
        Ok(HandoffBrief {
            id,
            agent_id,
            anchored_state_id,
            pinned_objective,
            verified_progress: serde_json::from_str(&verified_progress_json)?,
            pinned_decisions: serde_json::from_str(&pinned_decisions_json)?,
            ruled_out_paths: serde_json::from_str(&ruled_out_paths_json)?,
            next_actions: serde_json::from_str(&next_actions_json)?,
            token_count: token_count_raw.max(0) as usize,
        })
    })();

    Ok(parsed)
}

fn row_to_message(row: &Row<'_>) -> rusqlite::Result<AgentMessage> {
    let pinned_raw: i64 = row.get(4)?;
    let timestamp_raw: i64 = row.get(6)?;
    Ok(AgentMessage {
        id: row.get(0)?,
        channel: row.get(1)?,
        from_agent: row.get(2)?,
        state_node_id: row.get(3)?,
        pinned: pinned_raw != 0,
        body: row.get(5)?,
        timestamp_ms: timestamp_raw.max(0) as u64,
    })
}

fn row_to_semantic_lease(row: &Row<'_>) -> rusqlite::Result<SemanticLease> {
    let acquired_raw: i64 = row.get(5)?;
    Ok(SemanticLease {
        id: row.get(0)?,
        workspace_id: row.get(1)?,
        agent_id: row.get(2)?,
        file_path: row.get(3)?,
        symbol_name: row.get(4)?,
        symbol_kind: row.get(6)?,
        acquired_at_ms: acquired_raw.max(0) as u64,
    })
}

fn row_to_compute_event(row: &Row<'_>) -> rusqlite::Result<Result<ComputeEvent>> {
    let id: String = row.get(0)?;
    let agent_id: String = row.get(1)?;
    let workspace_id: String = row.get(2)?;
    let from_json: String = row.get(3)?;
    let to_json: String = row.get(4)?;
    let trigger_raw: String = row.get(5)?;
    let handoff_id: Option<String> = row.get(6)?;
    let state_node_id: String = row.get(7)?;
    let timestamp_raw: i64 = row.get(8)?;

    let parsed = (|| -> Result<ComputeEvent> {
        let from_compute: ComputeProfile = serde_json::from_str(&from_json)?;
        let to_compute: ComputeProfile = serde_json::from_str(&to_json)?;
        let trigger: HandoffTrigger = serde_json::from_str(&format!("\"{trigger_raw}\""))?;
        Ok(ComputeEvent {
            id,
            agent_id,
            workspace_id,
            from_compute,
            to_compute,
            trigger,
            handoff_id,
            state_node_id,
            timestamp_ms: timestamp_raw.max(0) as u64,
        })
    })();

    Ok(parsed)
}

const STATE_NODE_SELECT_COLS: &str = "\
    id, git_tree_sha, parents_json, workspace_id, agent_id, role, compute_json, \
    timestamp_ms, intent, handoff_id, ready_for_gate, touched_symbols_json, verification_json";

/// What a workspace name comes to as a folder name on Windows and macOS: letters without
/// case, and no dots or spaces at the end. Two names with one key are one folder there
/// (`KNOWN-LIMITS.md` 6.17), so the store treats them as one name everywhere.
pub fn workspace_name_key(name: &str) -> String {
    name.trim_end_matches(['.', ' ']).to_lowercase()
}

fn insert_state_node_with(conn: &Connection, node: &StateNode) -> Result<()> {
    let parents_json = serde_json::to_string(&node.parents)?;
    let compute_json = serde_json::to_string(&node.compute)?;
    let touched_symbols_json = serde_json::to_string(&node.touched_symbols)?;
    let verification_status = verification_status_key(&node.verification);
    let verification_json = serde_json::to_string(&node.verification)?;

    conn.execute(
        "INSERT INTO state_nodes ( \
            id, git_tree_sha, parents_json, workspace_id, agent_id, role, compute_json, \
            timestamp_ms, intent, handoff_id, ready_for_gate, touched_symbols_json, \
            verification_status, verification_json \
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            node.id,
            node.git_tree_sha,
            parents_json,
            node.workspace_id,
            node.agent_id,
            node.role.to_string(),
            compute_json,
            node.timestamp_ms as i64,
            node.intent,
            node.handoff_id,
            i64::from(node.ready_for_gate),
            touched_symbols_json,
            verification_status,
            verification_json,
        ],
    )?;
    Ok(())
}

/// Store key of [`reverifications`]: a JSON list of [`ReverificationNote`].
pub const REVERIFICATIONS_META_KEY: &str = "reverifications";

/// The last re-verification per promote target (`GateStatus::reverifications`). Empty if there
/// is none, or nothing readable.
pub fn reverifications(store: &dyn StateStore) -> Vec<crate::types::ReverificationNote> {
    let raw = store.get_meta(REVERIFICATIONS_META_KEY).ok().flatten();
    raw.and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

/// Keep `note` as the last re-verification for its target branch, in place of an earlier one.
pub fn record_reverification(
    store: &dyn StateStore,
    note: crate::types::ReverificationNote,
) -> Result<()> {
    let mut notes = reverifications(store);
    notes.retain(|kept| kept.target_branch != note.target_branch);
    notes.push(note);
    notes.sort_by(|a, b| a.target_branch.cmp(&b.target_branch));
    store.set_meta(REVERIFICATIONS_META_KEY, &serde_json::to_string(&notes)?)
}

/// Store key of [`shadow_base_notes`]: a JSON list of sentences.
pub const SHADOW_BASE_NOTES_META_KEY: &str = "shadow_base_notes";

/// What the gate last noted about promoted work that shadow-main does not build on
/// (`GateStatus::shadow_base_notes`). Empty if there is nothing, or nothing readable.
pub fn shadow_base_notes(store: &dyn StateStore) -> Vec<String> {
    let raw = store.get_meta(SHADOW_BASE_NOTES_META_KEY).ok().flatten();
    raw.and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

/// The stored workspace whose folder `path` is, under any name the file system has for it: on
/// Windows a folder has a short name too (`WORKER~1`), and anywhere a link can lead to it. A new
/// workspace must not be laid out there: that would lose the work in it. `None` when `path`
/// does not exist yet.
pub fn workspace_in_folder(
    store: &dyn StateStore,
    path: &std::path::Path,
) -> Result<Option<WorkspaceRecord>> {
    let Ok(real) = path.canonicalize() else {
        return Ok(None);
    };
    let same = |ws: &WorkspaceRecord| ws.path.canonicalize().is_ok_and(|p| p == real);
    Ok(store.list_workspaces()?.into_iter().find(same))
}

/// The stored workspace name with the key of `name`, if there is one.
fn same_folder_name(conn: &Connection, name: &str) -> Result<Option<String>> {
    let key = workspace_name_key(name);
    let mut stmt = conn.prepare("SELECT name FROM workspaces ORDER BY name = ?1 DESC")?;
    let names = stmt.query_map(params![name], |row| row.get::<_, String>(0))?;
    for stored in names {
        let stored = stored?;
        if workspace_name_key(&stored) == key {
            return Ok(Some(stored));
        }
    }
    Ok(None)
}

impl StateStore for SqliteStateStore {
    fn insert_workspace(&self, ws: &WorkspaceRecord) -> Result<()> {
        let conn = self.lock_conn()?;
        // `Worker-1` and `worker-1` are one folder on Windows and macOS (6.17).
        if let Some(taken) = same_folder_name(&conn, &ws.name)? {
            return Err(RlyError::WorkspaceAlreadyExists(taken));
        }
        let compute_json = serde_json::to_string(&ws.compute)?;
        let res = conn.execute(
            "INSERT INTO workspaces ( \
                id, name, path, agent_id, role, compute_json, base_tree_sha, \
                head_state_id, port_offset, driver_kind, status, created_at_ms \
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                ws.id,
                ws.name,
                ws.path.to_string_lossy().as_ref(),
                ws.agent_id,
                ws.role.to_string(),
                compute_json,
                ws.base_tree_sha,
                ws.head_state_id,
                i64::from(ws.port_offset),
                ws.driver_kind.to_string(),
                ws.status.to_string(),
                ws.created_at_ms as i64,
            ],
        );

        match res {
            Ok(_) => Ok(()),
            Err(rusqlite::Error::SqliteFailure(err, _))
                if err.code == ErrorCode::ConstraintViolation
                    && (err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
                        || err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_PRIMARYKEY) =>
            {
                Err(RlyError::WorkspaceAlreadyExists(ws.name.clone()))
            }
            Err(err) => Err(err.into()),
        }
    }

    fn get_workspace(&self, id_or_name: &str) -> Result<Option<WorkspaceRecord>> {
        let conn = self.lock_conn()?;
        let row = conn
            .query_row(
                "SELECT id, name, path, agent_id, role, compute_json, base_tree_sha, \
                        head_state_id, port_offset, driver_kind, status, created_at_ms \
                 FROM workspaces \
                 WHERE id = ?1 OR name = ?1 \
                 ORDER BY CASE WHEN id = ?1 THEN 0 ELSE 1 END \
                 LIMIT 1",
                params![id_or_name],
                row_to_workspace,
            )
            .optional()?;
        // No such id or name as written: the name that is the same folder, if there is one.
        let row = match row {
            Some(row) => Some(row),
            None => match same_folder_name(&conn, id_or_name)? {
                Some(name) => conn
                    .query_row(
                        "SELECT id, name, path, agent_id, role, compute_json, base_tree_sha, \
                                head_state_id, port_offset, driver_kind, status, created_at_ms \
                         FROM workspaces WHERE name = ?1 LIMIT 1",
                        params![name],
                        row_to_workspace,
                    )
                    .optional()?,
                None => None,
            },
        };
        match row {
            Some(parsed) => Ok(Some(parsed?)),
            None => Ok(None),
        }
    }

    fn list_workspaces(&self) -> Result<Vec<WorkspaceRecord>> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, name, path, agent_id, role, compute_json, base_tree_sha, \
                    head_state_id, port_offset, driver_kind, status, created_at_ms \
             FROM workspaces \
             ORDER BY created_at_ms ASC, id ASC",
        )?;
        let rows = stmt.query_map([], row_to_workspace)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row??);
        }
        Ok(out)
    }

    fn update_workspace_head(&self, workspace_id: &str, head_state_id: Option<&str>) -> Result<()> {
        let conn = self.lock_conn()?;
        let affected = conn.execute(
            "UPDATE workspaces SET head_state_id = ?1 WHERE id = ?2 OR name = ?2",
            params![head_state_id, workspace_id],
        )?;
        if affected == 0 {
            return Err(RlyError::WorkspaceNotFound(workspace_id.to_string()));
        }
        Ok(())
    }

    fn update_workspace_base(&self, workspace_id: &str, base_tree_sha: &str) -> Result<()> {
        let conn = self.lock_conn()?;
        let affected = conn.execute(
            "UPDATE workspaces SET base_tree_sha = ?1 WHERE id = ?2 OR name = ?2",
            params![base_tree_sha, workspace_id],
        )?;
        if affected == 0 {
            return Err(RlyError::WorkspaceNotFound(workspace_id.to_string()));
        }
        Ok(())
    }

    fn update_workspace_compute(&self, workspace_id: &str, compute: &ComputeProfile) -> Result<()> {
        let conn = self.lock_conn()?;
        let compute_json = serde_json::to_string(compute)?;
        let affected = conn.execute(
            "UPDATE workspaces SET compute_json = ?1 WHERE id = ?2 OR name = ?2",
            params![compute_json, workspace_id],
        )?;
        if affected == 0 {
            return Err(RlyError::WorkspaceNotFound(workspace_id.to_string()));
        }
        Ok(())
    }

    fn next_port_offset(&self, base: u16, step: u16) -> Result<u16> {
        let conn = self.lock_conn()?;
        let max_offset: Option<i64> =
            conn.query_row("SELECT MAX(port_offset) FROM workspaces", [], |row| {
                row.get(0)
            })?;
        match max_offset {
            None => Ok(base),
            Some(max_existing) if max_existing < i64::from(base) => Ok(base),
            Some(max_existing) => {
                let effective_step = i64::from(step.max(1));
                let next = max_existing.saturating_add(effective_step);
                u16::try_from(next).map_err(|_| {
                    RlyError::Config(format!(
                        "port offset overflow: next offset {next} exceeds u16::MAX"
                    ))
                })
            }
        }
    }

    fn insert_state_node(&self, node: &StateNode) -> Result<()> {
        let conn = self.lock_conn()?;
        insert_state_node_with(&conn, node)
    }

    fn append_state_node(&self, node: &StateNode) -> Result<StateNode> {
        let mut conn = self.lock_conn()?;
        // The write lock from the start, so that another process reads the head after this.
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let found: Option<(String, Option<String>)> = tx
            .query_row(
                "SELECT id, head_state_id FROM workspaces WHERE id = ?1 OR name = ?1",
                params![node.workspace_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((workspace_id, head)) = found else {
            return Err(RlyError::WorkspaceNotFound(node.workspace_id.clone()));
        };
        let mut node = node.clone();
        // A state that waited for the lock has an earlier time than the one recorded meanwhile,
        // and lists sort by time: never older than its parent.
        if let Some(head) = &head {
            let parent_time: Option<i64> = tx
                .query_row(
                    "SELECT timestamp_ms FROM state_nodes WHERE id = ?1",
                    params![head],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(parent_time) = parent_time {
                node.timestamp_ms = node.timestamp_ms.max(parent_time as u64);
            }
        }
        node.parents = head.into_iter().collect();
        insert_state_node_with(&tx, &node)?;
        tx.execute(
            "UPDATE workspaces SET head_state_id = ?1 WHERE id = ?2",
            params![node.id, workspace_id],
        )?;
        tx.commit()?;
        Ok(node)
    }

    fn get_state_node(&self, id_or_prefix: &str) -> Result<Option<StateNode>> {
        if id_or_prefix.is_empty() {
            return Ok(None);
        }
        let conn = self.lock_conn()?;
        let exact_sql = format!("SELECT {STATE_NODE_SELECT_COLS} FROM state_nodes WHERE id = ?1");
        if let Some(parsed) = conn
            .query_row(&exact_sql, params![id_or_prefix], row_to_state_node)
            .optional()?
        {
            return Ok(Some(parsed?));
        }

        let prefix_sql = format!(
            "SELECT {STATE_NODE_SELECT_COLS} FROM state_nodes \
             WHERE substr(id, 1, length(?1)) = ?1 \
             ORDER BY id ASC \
             LIMIT {}",
            AMBIGUOUS_IDS_SHOWN + 1
        );
        let mut stmt = conn.prepare(&prefix_sql)?;
        let rows = stmt.query_map(params![id_or_prefix], row_to_state_node)?;
        let mut matches = Vec::new();
        for row in rows {
            matches.push(row??);
        }
        match matches.len() {
            0 => Ok(None),
            1 => Ok(matches.into_iter().next()),
            _ => Err(ambiguous_state_node(
                id_or_prefix,
                matches.iter().map(|node| node.id.as_str()),
            )),
        }
    }

    fn list_state_nodes(&self, workspace_id: Option<&str>) -> Result<Vec<StateNode>> {
        let conn = self.lock_conn()?;
        let mut out = Vec::new();
        match workspace_id {
            Some(ws_id) => {
                let sql = format!(
                    "SELECT {STATE_NODE_SELECT_COLS} FROM state_nodes \
                     WHERE workspace_id = ?1 \
                     ORDER BY timestamp_ms ASC, id ASC"
                );
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt.query_map(params![ws_id], row_to_state_node)?;
                for row in rows {
                    out.push(row??);
                }
            }
            None => {
                let sql = format!(
                    "SELECT {STATE_NODE_SELECT_COLS} FROM state_nodes \
                     ORDER BY timestamp_ms ASC, id ASC"
                );
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt.query_map([], row_to_state_node)?;
                for row in rows {
                    out.push(row??);
                }
            }
        }
        Ok(out)
    }

    fn list_ready_queue(&self) -> Result<Vec<StateNode>> {
        let conn = self.lock_conn()?;
        let sql = format!(
            "SELECT {STATE_NODE_SELECT_COLS} FROM state_nodes \
             WHERE ready_for_gate = 1 \
               AND verification_status IN ('unverified', 'queued') \
             ORDER BY timestamp_ms ASC, id ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], row_to_state_node)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row??);
        }
        Ok(out)
    }

    fn update_state_verification(&self, state_id: &str, state: &VerificationState) -> Result<()> {
        let conn = self.lock_conn()?;
        let status = verification_status_key(state);
        let json = serde_json::to_string(state)?;
        let affected = conn.execute(
            "UPDATE state_nodes \
             SET verification_status = ?1, verification_json = ?2 \
             WHERE id = ?3",
            params![status, json, state_id],
        )?;
        if affected == 0 {
            return Err(RlyError::StateNodeNotFound(state_id.to_string()));
        }
        Ok(())
    }

    fn record_verification_run(&self, run: &VerificationRunRecord) -> Result<()> {
        let conn = self.lock_conn()?;
        let report_json = serde_json::to_string(&run.report)?;
        conn.execute(
            "INSERT INTO verification_runs ( \
                id, state_node_id, workspace_id, base_tree_sha, merged_tree_sha, \
                status, report_json, timestamp_ms \
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                run.id,
                run.state_node_id,
                run.workspace_id,
                run.base_tree_sha,
                run.merged_tree_sha,
                run.status,
                report_json,
                run.timestamp_ms as i64,
            ],
        )?;
        Ok(())
    }

    fn list_verification_runs(&self, state_id: Option<&str>) -> Result<Vec<VerificationRunRecord>> {
        let conn = self.lock_conn()?;
        let mut out = Vec::new();
        match state_id {
            Some(sid) => {
                let mut stmt = conn.prepare(
                    "SELECT id, state_node_id, workspace_id, base_tree_sha, merged_tree_sha, \
                            status, report_json, timestamp_ms \
                     FROM verification_runs \
                     WHERE state_node_id = ?1 \
                     ORDER BY timestamp_ms ASC, id ASC",
                )?;
                let rows = stmt.query_map(params![sid], row_to_verification_run)?;
                for row in rows {
                    out.push(row??);
                }
            }
            None => {
                let mut stmt = conn.prepare(
                    "SELECT id, state_node_id, workspace_id, base_tree_sha, merged_tree_sha, \
                            status, report_json, timestamp_ms \
                     FROM verification_runs \
                     ORDER BY timestamp_ms ASC, id ASC",
                )?;
                let rows = stmt.query_map([], row_to_verification_run)?;
                for row in rows {
                    out.push(row??);
                }
            }
        }
        Ok(out)
    }

    fn insert_handoff_brief(&self, brief: &HandoffBrief) -> Result<()> {
        let conn = self.lock_conn()?;
        let verified_progress_json = serde_json::to_string(&brief.verified_progress)?;
        let pinned_decisions_json = serde_json::to_string(&brief.pinned_decisions)?;
        let ruled_out_paths_json = serde_json::to_string(&brief.ruled_out_paths)?;
        let next_actions_json = serde_json::to_string(&brief.next_actions)?;
        conn.execute(
            "INSERT INTO handoff_briefs ( \
                id, agent_id, anchored_state_id, pinned_objective, \
                verified_progress_json, pinned_decisions_json, ruled_out_paths_json, \
                next_actions_json, token_count \
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                brief.id,
                brief.agent_id,
                brief.anchored_state_id,
                brief.pinned_objective,
                verified_progress_json,
                pinned_decisions_json,
                ruled_out_paths_json,
                next_actions_json,
                brief.token_count as i64,
            ],
        )?;
        Ok(())
    }

    fn get_handoff_brief(&self, id: &str) -> Result<Option<HandoffBrief>> {
        let conn = self.lock_conn()?;
        let row = conn
            .query_row(
                "SELECT id, agent_id, anchored_state_id, pinned_objective, \
                        verified_progress_json, pinned_decisions_json, ruled_out_paths_json, \
                        next_actions_json, token_count \
                 FROM handoff_briefs WHERE id = ?1",
                params![id],
                row_to_handoff_brief,
            )
            .optional()?;
        match row {
            Some(parsed) => Ok(Some(parsed?)),
            None => Ok(None),
        }
    }

    fn list_handoff_briefs(&self, agent_id: Option<&str>) -> Result<Vec<HandoffBrief>> {
        let conn = self.lock_conn()?;
        let mut out = Vec::new();
        match agent_id {
            Some(aid) => {
                let mut stmt = conn.prepare(
                    "SELECT id, agent_id, anchored_state_id, pinned_objective, \
                            verified_progress_json, pinned_decisions_json, ruled_out_paths_json, \
                            next_actions_json, token_count \
                     FROM handoff_briefs \
                     WHERE agent_id = ?1 \
                     ORDER BY id ASC",
                )?;
                let rows = stmt.query_map(params![aid], row_to_handoff_brief)?;
                for row in rows {
                    out.push(row??);
                }
            }
            None => {
                let mut stmt = conn.prepare(
                    "SELECT id, agent_id, anchored_state_id, pinned_objective, \
                            verified_progress_json, pinned_decisions_json, ruled_out_paths_json, \
                            next_actions_json, token_count \
                     FROM handoff_briefs \
                     ORDER BY id ASC",
                )?;
                let rows = stmt.query_map([], row_to_handoff_brief)?;
                for row in rows {
                    out.push(row??);
                }
            }
        }
        Ok(out)
    }

    fn insert_message(&self, msg: &AgentMessage) -> Result<()> {
        let conn = self.lock_conn()?;
        conn.execute(
            "INSERT INTO bus_messages ( \
                id, channel, from_agent, state_node_id, pinned, body, timestamp_ms \
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                msg.id,
                msg.channel,
                msg.from_agent,
                msg.state_node_id,
                i64::from(msg.pinned),
                msg.body,
                msg.timestamp_ms as i64,
            ],
        )?;
        Ok(())
    }

    fn list_messages(&self, channel: Option<&str>) -> Result<Vec<AgentMessage>> {
        self.list_messages_since(channel, None)
    }

    fn list_messages_since(
        &self,
        channel: Option<&str>,
        since_id: Option<&str>,
    ) -> Result<Vec<AgentMessage>> {
        let conn = self.lock_conn()?;
        let mut out = Vec::new();
        match (channel, since_id) {
            (Some(ch), Some(since)) => {
                let mut stmt = conn.prepare(
                    "SELECT id, channel, from_agent, state_node_id, pinned, body, timestamp_ms \
                     FROM bus_messages \
                     WHERE channel = ?1 AND id > ?2 \
                     ORDER BY timestamp_ms ASC, id ASC",
                )?;
                let rows = stmt.query_map(params![ch, since], row_to_message)?;
                for row in rows {
                    out.push(row?);
                }
            }
            (Some(ch), None) => {
                let mut stmt = conn.prepare(
                    "SELECT id, channel, from_agent, state_node_id, pinned, body, timestamp_ms \
                     FROM bus_messages \
                     WHERE channel = ?1 \
                     ORDER BY timestamp_ms ASC, id ASC",
                )?;
                let rows = stmt.query_map(params![ch], row_to_message)?;
                for row in rows {
                    out.push(row?);
                }
            }
            (None, Some(since)) => {
                let mut stmt = conn.prepare(
                    "SELECT id, channel, from_agent, state_node_id, pinned, body, timestamp_ms \
                     FROM bus_messages \
                     WHERE id > ?1 \
                     ORDER BY timestamp_ms ASC, id ASC",
                )?;
                let rows = stmt.query_map(params![since], row_to_message)?;
                for row in rows {
                    out.push(row?);
                }
            }
            (None, None) => {
                let mut stmt = conn.prepare(
                    "SELECT id, channel, from_agent, state_node_id, pinned, body, timestamp_ms \
                     FROM bus_messages \
                     ORDER BY timestamp_ms ASC, id ASC",
                )?;
                let rows = stmt.query_map([], row_to_message)?;
                for row in rows {
                    out.push(row?);
                }
            }
        }
        Ok(out)
    }

    fn list_pinned_decisions(&self) -> Result<Vec<AgentMessage>> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, channel, from_agent, state_node_id, pinned, body, timestamp_ms \
             FROM bus_messages \
             WHERE pinned = 1 OR channel = ?1 \
             ORDER BY timestamp_ms ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![CHANNEL_TEAM_DECISIONS], row_to_message)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    fn insert_compute_event(&self, event: &ComputeEvent) -> Result<()> {
        let conn = self.lock_conn()?;
        let from_json = serde_json::to_string(&event.from_compute)?;
        let to_json = serde_json::to_string(&event.to_compute)?;
        conn.execute(
            "INSERT INTO compute_events ( \
                id, agent_id, workspace_id, from_compute_json, to_compute_json, \
                trigger, handoff_id, state_node_id, timestamp_ms \
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                event.id,
                event.agent_id,
                event.workspace_id,
                from_json,
                to_json,
                event.trigger.to_string(),
                event.handoff_id,
                event.state_node_id,
                event.timestamp_ms as i64,
            ],
        )?;
        Ok(())
    }

    fn list_compute_events(&self, agent_id: Option<&str>) -> Result<Vec<ComputeEvent>> {
        let conn = self.lock_conn()?;
        let mut out = Vec::new();
        match agent_id {
            Some(aid) => {
                let mut stmt = conn.prepare(
                    "SELECT id, agent_id, workspace_id, from_compute_json, to_compute_json, \
                            trigger, handoff_id, state_node_id, timestamp_ms \
                     FROM compute_events \
                     WHERE agent_id = ?1 \
                     ORDER BY timestamp_ms ASC, id ASC",
                )?;
                let rows = stmt.query_map(params![aid], row_to_compute_event)?;
                for row in rows {
                    out.push(row??);
                }
            }
            None => {
                let mut stmt = conn.prepare(
                    "SELECT id, agent_id, workspace_id, from_compute_json, to_compute_json, \
                            trigger, handoff_id, state_node_id, timestamp_ms \
                     FROM compute_events \
                     ORDER BY timestamp_ms ASC, id ASC",
                )?;
                let rows = stmt.query_map([], row_to_compute_event)?;
                for row in rows {
                    out.push(row??);
                }
            }
        }
        Ok(out)
    }

    fn upsert_semantic_lease(&self, lease: &SemanticLease) -> Result<()> {
        let conn = self.lock_conn()?;
        conn.execute(INSERT_LEASE_SQL, lease_params(lease))?;
        Ok(())
    }

    fn replace_semantic_leases(
        &self,
        workspace_id: &str,
        file_path: &str,
        leases: &[SemanticLease],
    ) -> Result<()> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM semantic_leases WHERE workspace_id = ?1 AND file_path = ?2",
            params![workspace_id, file_path],
        )?;
        for lease in leases {
            tx.execute(INSERT_LEASE_SQL, lease_params(lease))?;
        }
        tx.commit()?;
        Ok(())
    }

    fn delete_semantic_leases(&self, workspace_id: &str, file_path: Option<&str>) -> Result<usize> {
        let conn = self.lock_conn()?;
        let n = match file_path {
            Some(file) => conn.execute(
                "DELETE FROM semantic_leases WHERE workspace_id = ?1 AND file_path = ?2",
                params![workspace_id, file],
            )?,
            None => conn.execute(
                "DELETE FROM semantic_leases WHERE workspace_id = ?1",
                params![workspace_id],
            )?,
        };
        Ok(n)
    }

    fn insert_semantic_alert(&self, alert: &SemanticAlert) -> Result<()> {
        let conn = self.lock_conn()?;
        conn.execute(
            "INSERT OR REPLACE INTO semantic_alerts (id, target_agent_id, alert_json, timestamp_ms) \
             VALUES (?1, ?2, ?3, ?4)",
            params![
                alert.id,
                alert.target_agent_id,
                serde_json::to_string(alert)?,
                alert.timestamp_ms as i64,
            ],
        )?;
        Ok(())
    }

    fn list_semantic_alerts(
        &self,
        target_agent_id: Option<&str>,
        since_id: Option<&str>,
    ) -> Result<Vec<SemanticAlert>> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, alert_json FROM semantic_alerts \
             WHERE (?1 IS NULL OR target_agent_id = ?1) \
             ORDER BY timestamp_ms ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![target_agent_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        let mut seen_since = since_id.is_none();
        for row in rows {
            let (id, json) = row?;
            if !seen_since {
                if Some(id.as_str()) == since_id {
                    seen_since = true;
                }
                continue;
            }
            out.push(serde_json::from_str::<SemanticAlert>(&json)?);
        }
        // Unknown `since_id`: fall back to the full list rather than hiding alerts.
        if !seen_since {
            return self.list_semantic_alerts_all(&conn, target_agent_id);
        }
        Ok(out)
    }

    fn list_semantic_leases(&self) -> Result<Vec<SemanticLease>> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, workspace_id, agent_id, file_path, symbol_name, acquired_at_ms, symbol_kind \
             FROM semantic_leases \
             ORDER BY acquired_at_ms ASC, id ASC",
        )?;
        let rows = stmt.query_map([], row_to_semantic_lease)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    fn put_daemon_state(&self, namespace: &str, key: &str, value_json: &str) -> Result<()> {
        let conn = self.lock_conn()?;
        conn.execute(
            "INSERT INTO daemon_state (namespace, key, value_json, updated_at_ms) \
             VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT(namespace, key) DO UPDATE SET \
                value_json = excluded.value_json, updated_at_ms = excluded.updated_at_ms",
            params![namespace, key, value_json, crate::types::now_ms() as i64],
        )?;
        Ok(())
    }

    fn get_daemon_state(&self, namespace: &str, key: &str) -> Result<Option<String>> {
        let conn = self.lock_conn()?;
        let value = conn
            .query_row(
                "SELECT value_json FROM daemon_state WHERE namespace = ?1 AND key = ?2",
                params![namespace, key],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        Ok(value)
    }

    fn list_daemon_state(&self, namespace: &str) -> Result<Vec<(String, String)>> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            "SELECT key, value_json FROM daemon_state WHERE namespace = ?1 ORDER BY key ASC",
        )?;
        let rows = stmt.query_map(params![namespace], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    fn delete_daemon_state(&self, namespace: &str, key: Option<&str>) -> Result<usize> {
        let conn = self.lock_conn()?;
        let n = match key {
            Some(key) => conn.execute(
                "DELETE FROM daemon_state WHERE namespace = ?1 AND key = ?2",
                params![namespace, key],
            )?,
            None => conn.execute(
                "DELETE FROM daemon_state WHERE namespace = ?1",
                params![namespace],
            )?,
        };
        Ok(n)
    }

    fn get_meta(&self, key: &str) -> Result<Option<String>> {
        let conn = self.lock_conn()?;
        let value = conn
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?;
        Ok(value)
    }

    fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.lock_conn()?;
        conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ConflictDetail, EffortLevel};
    use tempfile::tempdir;

    fn sample_workspace(
        id: &str,
        name: &str,
        port_offset: u16,
        created_at_ms: u64,
    ) -> WorkspaceRecord {
        WorkspaceRecord {
            id: id.to_string(),
            name: name.to_string(),
            path: PathBuf::from(format!(".relay/workspaces/{name}")),
            agent_id: format!("agent-{name}"),
            role: AgentRole::Worker,
            compute: ComputeProfile {
                cli: "agy".to_string(),
                model: "gemini-4-neon-high".to_string(),
                effort: EffortLevel::XHigh,
            },
            base_tree_sha: "4b825dc642cb6eb9a060e54bf8d69288fbee4904".to_string(),
            head_state_id: None,
            port_offset,
            driver_kind: WorkspaceDriverKind::WindowsNtfsFallback,
            status: WorkspaceStatus::Active,
            created_at_ms,
        }
    }

    fn sample_node(
        id: &str,
        ws_id: &str,
        ts: u64,
        ready: bool,
        verification: VerificationState,
    ) -> StateNode {
        StateNode {
            id: id.to_string(),
            git_tree_sha: format!("tree_{id}"),
            parents: vec!["parent_0".to_string()],
            workspace_id: ws_id.to_string(),
            agent_id: "worker-1".to_string(),
            role: AgentRole::Worker,
            compute: ComputeProfile::default(),
            timestamp_ms: ts,
            intent: format!("intent for {id}"),
            handoff_id: None,
            ready_for_gate: ready,
            touched_symbols: vec![SymbolRef {
                file_path: "src/lib.rs".to_string(),
                symbol_name: "compute".to_string(),
                kind: "function".to_string(),
            }],
            verification,
        }
    }

    #[test]
    fn a_new_state_takes_the_head_as_its_parent_and_becomes_the_head() {
        let store = SqliteStateStore::open_in_memory().unwrap();
        store
            .insert_workspace(&sample_workspace("ws1", "alpha", 0, 1))
            .unwrap();

        // What the caller read before is not used: the parent is the head at that moment.
        let first = store
            .append_state_node(&sample_node(
                "n1",
                "ws1",
                1,
                false,
                VerificationState::Unverified,
            ))
            .unwrap();
        assert!(first.parents.is_empty(), "{first:?}");
        let second = store
            .append_state_node(&sample_node(
                "n2",
                "ws1",
                2,
                false,
                VerificationState::Unverified,
            ))
            .unwrap();
        assert_eq!(second.parents, ["n1"]);
        // One that waited and carries an earlier time is not older than its parent.
        assert_eq!(third_time(&store), 2);
        // By name too, as `update_workspace_head` takes it.
        let third = store
            .append_state_node(&sample_node(
                "n3",
                "alpha",
                3,
                false,
                VerificationState::Unverified,
            ))
            .unwrap();
        assert_eq!(third.parents, ["n2"]);

        let head = store.get_workspace("ws1").unwrap().unwrap().head_state_id;
        assert_eq!(head.as_deref(), Some("n3"));
        assert_eq!(store.get_state_node("n2").unwrap().unwrap().parents, ["n1"]);
    }

    /// The time stored for a state appended with time 1 after one with time 2; it is rewound
    /// afterwards so that the caller's history is as before.
    fn third_time(store: &SqliteStateStore) -> u64 {
        let late = store
            .append_state_node(&sample_node(
                "late",
                "ws1",
                1,
                false,
                VerificationState::Unverified,
            ))
            .unwrap();
        store.update_workspace_head("ws1", Some("n2")).unwrap();
        late.timestamp_ms
    }

    #[test]
    fn a_state_that_cannot_be_stored_leaves_the_head_where_it_was() {
        let store = SqliteStateStore::open_in_memory().unwrap();
        store
            .insert_workspace(&sample_workspace("ws1", "alpha", 0, 1))
            .unwrap();
        let node = sample_node("n1", "ws1", 1, false, VerificationState::Unverified);
        store.append_state_node(&node).unwrap();

        // The same id again is refused, and so is a workspace that is not there.
        assert!(store.append_state_node(&node).is_err());
        let stray = sample_node("n9", "nowhere", 2, false, VerificationState::Unverified);
        assert!(matches!(
            store.append_state_node(&stray),
            Err(RlyError::WorkspaceNotFound(_))
        ));

        let head = store.get_workspace("ws1").unwrap().unwrap().head_state_id;
        assert_eq!(head.as_deref(), Some("n1"));
        assert!(store.get_state_node("n9").unwrap().is_none());
    }

    #[test]
    fn states_of_one_workspace_from_many_threads_form_one_line() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("relay.db");
        let store = std::sync::Arc::new(SqliteStateStore::open(&path).unwrap());
        store
            .insert_workspace(&sample_workspace("ws1", "alpha", 0, 1))
            .unwrap();

        // Two connections, as the daemon and a `rly` command have.
        let other = std::sync::Arc::new(SqliteStateStore::open(&path).unwrap());
        let threads: Vec<_> = (0..4)
            .map(|thread| {
                let store = if thread % 2 == 0 {
                    store.clone()
                } else {
                    other.clone()
                };
                std::thread::spawn(move || {
                    for step in 0..10 {
                        let id = format!("n{thread}_{step}");
                        let node = sample_node(&id, "ws1", 1, false, VerificationState::Unverified);
                        store.append_state_node(&node).unwrap();
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }

        // From the head back, every state is met once.
        let mut at = store.get_workspace("ws1").unwrap().unwrap().head_state_id;
        let mut seen = 0;
        while let Some(id) = at {
            let node = store.get_state_node(&id).unwrap().unwrap();
            assert!(node.parents.len() <= 1, "{node:?}");
            at = node.parents.first().cloned();
            seen += 1;
        }
        assert_eq!(seen, 40);
    }

    #[test]
    fn the_base_of_a_workspace_can_be_moved() {
        let store = SqliteStateStore::open_in_memory().unwrap();
        store
            .insert_workspace(&sample_workspace("ws1", "alpha", 0, 1))
            .unwrap();
        store
            .update_workspace_base("alpha", "tree_after_sync")
            .unwrap();
        let base = store.get_workspace("ws1").unwrap().unwrap().base_tree_sha;
        assert_eq!(base, "tree_after_sync");
        assert!(matches!(
            store.update_workspace_base("nowhere", "tree"),
            Err(RlyError::WorkspaceNotFound(_))
        ));
    }

    #[test]
    fn the_last_reverification_is_kept_per_target() {
        let store = SqliteStateStore::open_in_memory().unwrap();
        assert!(reverifications(&store).is_empty());
        let note = |target: &str, passed: bool, at: u64| crate::types::ReverificationNote {
            target_branch: target.to_string(),
            state_ids: vec!["n1".to_string()],
            passed,
            summary: "exit 1".to_string(),
            finished_at_ms: at,
        };
        record_reverification(&store, note("release", false, 1)).unwrap();
        record_reverification(&store, note("main", false, 2)).unwrap();
        record_reverification(&store, note("release", true, 3)).unwrap();

        let kept = reverifications(&store);
        assert_eq!(kept.len(), 2, "{kept:?}");
        assert_eq!(kept[0].target_branch, "main");
        assert!(kept[1].passed && kept[1].finished_at_ms == 3, "{kept:?}");
    }

    #[test]
    fn opens_file_db_in_wal_mode_with_foreign_keys_and_migrations() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join(".relay").join("relay.db");
        let store = SqliteStateStore::open(&db_path).unwrap();

        assert_eq!(store.journal_mode().unwrap().to_ascii_lowercase(), "wal");
        assert!(store.foreign_keys_enabled().unwrap());
        assert_eq!(
            store.get_meta("schema_version").unwrap().as_deref(),
            Some("4")
        );

        // Re-opening is idempotent.
        drop(store);
        let store2 = SqliteStateStore::open(&db_path).unwrap();
        assert_eq!(
            store2.get_meta("schema_version").unwrap().as_deref(),
            Some("4")
        );
    }

    #[test]
    fn workspace_names_that_differ_only_in_case_are_one_name() {
        let store = SqliteStateStore::open_in_memory().unwrap();
        store
            .insert_workspace(&sample_workspace("ws_01", "Worker-1", 100, 1000))
            .unwrap();
        let dup = store.insert_workspace(&sample_workspace("ws_02", "worker-1", 200, 2000));
        assert!(matches!(dup, Err(RlyError::WorkspaceAlreadyExists(name)) if name == "Worker-1"));
        assert_eq!(
            store.get_workspace("WORKER-1").unwrap().unwrap().id,
            "ws_01"
        );
        // An id is matched as written.
        assert!(store.get_workspace("WS_01").unwrap().is_none());
        // Windows drops dots and spaces at the end of a folder name, and case is not only ASCII.
        let dot = store.insert_workspace(&sample_workspace("ws_03", "worker-1.", 300, 3000));
        assert!(matches!(dot, Err(RlyError::WorkspaceAlreadyExists(_))));
        store
            .insert_workspace(&sample_workspace("ws_04", "w\u{f6}rker", 400, 4000))
            .unwrap();
        let upper = store.insert_workspace(&sample_workspace("ws_05", "W\u{d6}RKER", 500, 5000));
        assert!(matches!(upper, Err(RlyError::WorkspaceAlreadyExists(_))));
        assert_eq!(workspace_name_key("Worker-1. ."), "worker-1");
    }

    #[test]
    fn workspace_crud_lookup_and_port_offset() {
        let store = SqliteStateStore::open_in_memory().unwrap();
        assert_eq!(store.next_port_offset(100, 100).unwrap(), 100);

        let ws1 = sample_workspace("ws_01", "backend", 100, 1000);
        store.insert_workspace(&ws1).unwrap();

        // Duplicate name or id yields WorkspaceAlreadyExists.
        let dup = sample_workspace("ws_02", "backend", 200, 1001);
        assert!(matches!(
            store.insert_workspace(&dup),
            Err(RlyError::WorkspaceAlreadyExists(_))
        ));

        assert_eq!(store.next_port_offset(100, 100).unwrap(), 200);
        let ws2 = sample_workspace("ws_02", "frontend", 200, 2000);
        store.insert_workspace(&ws2).unwrap();
        assert_eq!(store.next_port_offset(100, 100).unwrap(), 300);

        // Lookup by ID and by name.
        assert_eq!(store.get_workspace("ws_01").unwrap(), Some(ws1.clone()));
        assert_eq!(store.get_workspace("backend").unwrap(), Some(ws1));
        assert_eq!(store.get_workspace("missing").unwrap(), None);

        store
            .update_workspace_head("ws_01", Some("state_abc"))
            .unwrap();
        assert_eq!(
            store
                .get_workspace("ws_01")
                .unwrap()
                .unwrap()
                .head_state_id
                .as_deref(),
            Some("state_abc")
        );
        assert!(matches!(
            store.update_workspace_head("nonexistent", None),
            Err(RlyError::WorkspaceNotFound(_))
        ));

        let listed = store.list_workspaces().unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].id, "ws_01");
        assert_eq!(listed[1].id, "ws_02");
    }

    #[test]
    fn state_nodes_prefix_lookup_ordering_and_ready_queue() {
        let store = SqliteStateStore::open_in_memory().unwrap();

        let n_b = sample_node(
            "01JAAA222",
            "ws-1",
            200,
            true,
            VerificationState::Unverified,
        );
        let n_a = sample_node("01JAAA111", "ws-1", 200, true, VerificationState::Queued);
        let n_not_ready = sample_node(
            "01JBBB000",
            "ws-2",
            100,
            false,
            VerificationState::Unverified,
        );
        let n_done = sample_node(
            "01JCCC000",
            "ws-2",
            150,
            true,
            VerificationState::Integrated(VerificationReport {
                command: "cargo check".to_string(),
                exit_code: 0,
                stdout: "ok".to_string(),
                stderr: String::new(),
                duration_ms: 42,
                blamed_workspace_id: None,
                blamed_state_id: None,
                conflicts: vec![],
                summary: "passed".to_string(),
            }),
        );

        for n in [&n_b, &n_a, &n_not_ready, &n_done] {
            store.insert_state_node(n).unwrap();
        }

        // Exact match and unique prefix match.
        assert_eq!(
            store.get_state_node("01JAAA111").unwrap(),
            Some(n_a.clone())
        );
        assert_eq!(
            store.get_state_node("01JBBB").unwrap(),
            Some(n_not_ready.clone())
        );
        assert_eq!(store.get_state_node("01JZZZ").unwrap(), None);
        assert_eq!(store.get_state_node("").unwrap(), None);

        // Ambiguous prefix returns AmbiguousStateNode, which names the ids (8.2).
        let err = store.get_state_node("01JAAA").unwrap_err();
        assert!(matches!(err, RlyError::AmbiguousStateNode(_)), "{err:?}");
        let text = err.to_string();
        let named: Vec<&str> = [&n_a, &n_b, &n_not_ready, &n_done]
            .into_iter()
            .map(|node| node.id.as_str())
            .filter(|id| text.contains(id))
            .collect();
        let starts: Vec<&str> = [&n_a, &n_b, &n_not_ready, &n_done]
            .into_iter()
            .map(|node| node.id.as_str())
            .filter(|id| id.starts_with("01JAAA"))
            .collect();
        assert!(starts.len() > 1 && named == starts, "{text}");
        assert!(text.contains("Give more of the id"), "{text}");
        let many = ["a1", "a2", "a3", "a4", "a5", "a6"];
        let text = ambiguous_state_node("a", many.into_iter()).to_string();
        assert!(
            text.contains("a5, and more") && !text.contains("a6"),
            "{text}"
        );

        // Ordering: timestamp_ms ASC, id ASC.
        let all = store.list_state_nodes(None).unwrap();
        let ids: Vec<&str> = all.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["01JBBB000", "01JCCC000", "01JAAA111", "01JAAA222"]
        );

        let ws1_only = store.list_state_nodes(Some("ws-1")).unwrap();
        assert_eq!(ws1_only.len(), 2);
        assert_eq!(ws1_only[0].id, "01JAAA111");
        assert_eq!(ws1_only[1].id, "01JAAA222");

        // Ready queue: ready_for_gate=1 AND status IN ('unverified', 'queued').
        let queue = store.list_ready_queue().unwrap();
        let q_ids: Vec<&str> = queue.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(q_ids, vec!["01JAAA111", "01JAAA222"]);

        // Update verification removes node from ready queue.
        let failed = VerificationState::Failed(VerificationReport {
            command: "cargo test".to_string(),
            exit_code: 1,
            stdout: String::new(),
            stderr: "type mismatch".to_string(),
            duration_ms: 120,
            blamed_workspace_id: Some("ws-1".to_string()),
            blamed_state_id: Some("01JAAA111".to_string()),
            conflicts: vec![ConflictDetail {
                file_path: "src/lib.rs".to_string(),
                message: "conflict".to_string(),
                conflict_markers: None,
            }],
            summary: "failed".to_string(),
        });
        store
            .update_state_verification("01JAAA111", &failed)
            .unwrap();
        let updated = store.get_state_node("01JAAA111").unwrap().unwrap();
        assert_eq!(updated.verification, failed);

        let queue_after = store.list_ready_queue().unwrap();
        assert_eq!(queue_after.len(), 1);
        assert_eq!(queue_after[0].id, "01JAAA222");
    }

    #[test]
    fn verification_runs_handoffs_bus_messages_leases_and_meta() {
        let store = SqliteStateStore::open_in_memory().unwrap();
        let node = sample_node("S1_NODE", "ws-1", 100, true, VerificationState::Unverified);
        store.insert_state_node(&node).unwrap();

        let report = VerificationReport {
            command: "cargo check".to_string(),
            exit_code: 0,
            stdout: "ok".to_string(),
            stderr: String::new(),
            duration_ms: 10,
            blamed_workspace_id: None,
            blamed_state_id: None,
            conflicts: vec![],
            summary: "clean".to_string(),
        };
        let run = VerificationRunRecord {
            id: "run_1".to_string(),
            state_node_id: "S1_NODE".to_string(),
            workspace_id: "ws-1".to_string(),
            base_tree_sha: "base".to_string(),
            merged_tree_sha: Some("merged".to_string()),
            status: "VERIFIED_INTEGRATED".to_string(),
            report,
            timestamp_ms: 500,
        };
        store.record_verification_run(&run).unwrap();
        assert_eq!(
            store.list_verification_runs(Some("S1_NODE")).unwrap(),
            vec![run.clone()]
        );
        assert_eq!(store.list_verification_runs(None).unwrap(), vec![run]);

        let brief = HandoffBrief {
            id: "hf_1".to_string(),
            agent_id: "worker-1".to_string(),
            anchored_state_id: "S1_NODE".to_string(),
            pinned_objective: "Ship Slice 1".to_string(),
            verified_progress: vec!["store done".to_string()],
            pinned_decisions: vec!["WAL mode".to_string()],
            ruled_out_paths: vec!["custom vcs".to_string()],
            next_actions: vec!["implement git plumbing".to_string()],
            token_count: 256,
        };
        store.insert_handoff_brief(&brief).unwrap();
        assert_eq!(store.get_handoff_brief("hf_1").unwrap(), Some(brief));

        let m1 = AgentMessage {
            id: "msg_1".to_string(),
            channel: "#team-decisions".to_string(),
            from_agent: "lead".to_string(),
            state_node_id: "S1_NODE".to_string(),
            pinned: true,
            body: "Use WAL mode".to_string(),
            timestamp_ms: 100,
        };
        let m2 = AgentMessage {
            id: "msg_2".to_string(),
            channel: "#gate-events".to_string(),
            from_agent: "gate".to_string(),
            state_node_id: "S1_NODE".to_string(),
            pinned: false,
            body: "Gate passed".to_string(),
            timestamp_ms: 200,
        };
        store.insert_message(&m1).unwrap();
        store.insert_message(&m2).unwrap();
        assert_eq!(
            store.list_messages(Some("#team-decisions")).unwrap(),
            vec![m1.clone()]
        );
        assert_eq!(store.list_messages(None).unwrap(), vec![m1, m2]);

        let l1 = SemanticLease {
            id: "lease_1".to_string(),
            workspace_id: "ws-1".to_string(),
            agent_id: "worker-1".to_string(),
            file_path: "src/auth.rs".to_string(),
            symbol_name: "Session".to_string(),
            symbol_kind: "struct".to_string(),
            acquired_at_ms: 100,
        };
        store.upsert_semantic_lease(&l1).unwrap();
        let l1_updated = SemanticLease {
            id: "lease_2".to_string(),
            acquired_at_ms: 200,
            ..l1.clone()
        };
        store.upsert_semantic_lease(&l1_updated).unwrap();
        let leases = store.list_semantic_leases().unwrap();
        assert_eq!(leases, vec![l1_updated.clone()]);

        // Slice 3: atomic per-file replacement, release, and alerts.
        let mk = |id: &str, file: &str, sym: &str| SemanticLease {
            id: id.to_string(),
            file_path: file.to_string(),
            symbol_name: sym.to_string(),
            ..l1_updated.clone()
        };
        store
            .replace_semantic_leases(
                "ws-1",
                "src/auth.rs",
                &[
                    mk("a", "src/auth.rs", "Session"),
                    mk("b", "src/auth.rs", "verify"),
                ],
            )
            .unwrap();
        store
            .upsert_semantic_lease(&mk("c", "src/other.rs", "Other"))
            .unwrap();
        let names: Vec<String> = store
            .list_semantic_leases()
            .unwrap()
            .into_iter()
            .map(|l| l.id)
            .collect();
        assert_eq!(names, vec!["a", "b", "c"]);
        assert_eq!(
            store
                .delete_semantic_leases("ws-1", Some("src/auth.rs"))
                .unwrap(),
            2
        );
        assert_eq!(store.delete_semantic_leases("ws-1", None).unwrap(), 1);
        assert!(store.list_semantic_leases().unwrap().is_empty());

        let alert = |id: &str, target: &str, ts: u64| crate::semantic::SemanticAlert {
            id: id.to_string(),
            kind: crate::semantic::LeaseCollisionKind::ImportCoupled,
            lease_id: "a".to_string(),
            holder_agent_id: "worker-1".to_string(),
            holder_workspace_id: "ws-1".to_string(),
            target_agent_id: target.to_string(),
            target_file: "src/checkout.rs".to_string(),
            lease_file_path: "src/auth.rs".to_string(),
            symbol_name: "Session".to_string(),
            message: crate::semantic::format_semantic_alert("worker-1", "Session", "src/auth.rs"),
            timestamp_ms: ts,
        };
        store
            .insert_semantic_alert(&alert("al1", "worker-2", 10))
            .unwrap();
        store
            .insert_semantic_alert(&alert("al2", "worker-3", 20))
            .unwrap();
        store
            .insert_semantic_alert(&alert("al3", "worker-2", 30))
            .unwrap();
        let ids = |v: Vec<crate::semantic::SemanticAlert>| -> Vec<String> {
            v.into_iter().map(|a| a.id).collect()
        };
        assert_eq!(
            ids(store.list_semantic_alerts(None, None).unwrap()),
            vec!["al1", "al2", "al3"]
        );
        assert_eq!(
            ids(store.list_semantic_alerts(Some("worker-2"), None).unwrap()),
            vec!["al1", "al3"]
        );
        assert_eq!(
            ids(store
                .list_semantic_alerts(Some("worker-2"), Some("al1"))
                .unwrap()),
            vec!["al3"]
        );

        // Wave 4: durable daemon state survives independent of other tables.
        store
            .put_daemon_state("self_heal", "worker-1", "{\"a\":1}")
            .unwrap();
        store
            .put_daemon_state("self_heal", "worker-0", "{\"a\":0}")
            .unwrap();
        store
            .put_daemon_state("self_heal", "worker-1", "{\"a\":2}")
            .unwrap();
        store
            .put_daemon_state("open_prompts", "worker-1", "{}")
            .unwrap();
        assert_eq!(
            store
                .get_daemon_state("self_heal", "worker-1")
                .unwrap()
                .as_deref(),
            Some("{\"a\":2}")
        );
        assert_eq!(store.get_daemon_state("self_heal", "nobody").unwrap(), None);
        assert_eq!(
            store.list_daemon_state("self_heal").unwrap(),
            vec![
                ("worker-0".to_string(), "{\"a\":0}".to_string()),
                ("worker-1".to_string(), "{\"a\":2}".to_string()),
            ]
        );
        assert_eq!(
            store
                .delete_daemon_state("self_heal", Some("worker-0"))
                .unwrap(),
            1
        );
        assert_eq!(store.delete_daemon_state("self_heal", None).unwrap(), 1);
        assert!(store.list_daemon_state("self_heal").unwrap().is_empty());
        assert_eq!(store.list_daemon_state("open_prompts").unwrap().len(), 1);

        store.set_meta("shadow_base", "abc123").unwrap();
        assert_eq!(
            store.get_meta("shadow_base").unwrap().as_deref(),
            Some("abc123")
        );
        store.set_meta("shadow_base", "def456").unwrap();
        assert_eq!(
            store.get_meta("shadow_base").unwrap().as_deref(),
            Some("def456")
        );
    }
}
