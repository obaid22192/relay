use std::path::Path;
use std::sync::Mutex;

use rusqlite::Connection;

use crate::error::Result;
use crate::traits::StateStore;
use crate::types::{
    AgentMessage, HandoffBrief, SemanticLease, StateNode, VerificationRunRecord, VerificationState,
    WorkspaceRecord,
};

pub struct SqliteStateStore {
    _conn: Mutex<Connection>,
}

impl SqliteStateStore {
    pub fn open(db_path: &Path) -> Result<Self> {
        let conn = Connection::open(db_path)?;
        Ok(Self {
            _conn: Mutex::new(conn),
        })
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Ok(Self {
            _conn: Mutex::new(conn),
        })
    }
}

impl StateStore for SqliteStateStore {
    fn insert_workspace(&self, _ws: &WorkspaceRecord) -> Result<()> {
        unimplemented!("vcs-core: implement SqliteStateStore::insert_workspace")
    }

    fn get_workspace(&self, _id_or_name: &str) -> Result<Option<WorkspaceRecord>> {
        unimplemented!("vcs-core: implement SqliteStateStore::get_workspace")
    }

    fn list_workspaces(&self) -> Result<Vec<WorkspaceRecord>> {
        unimplemented!("vcs-core: implement SqliteStateStore::list_workspaces")
    }

    fn update_workspace_head(
        &self,
        _workspace_id: &str,
        _head_state_id: Option<&str>,
    ) -> Result<()> {
        unimplemented!("vcs-core: implement SqliteStateStore::update_workspace_head")
    }

    fn next_port_offset(&self, _base: u16, _step: u16) -> Result<u16> {
        unimplemented!("vcs-core: implement SqliteStateStore::next_port_offset")
    }

    fn insert_state_node(&self, _node: &StateNode) -> Result<()> {
        unimplemented!("vcs-core: implement SqliteStateStore::insert_state_node")
    }

    fn get_state_node(&self, _id_or_prefix: &str) -> Result<Option<StateNode>> {
        unimplemented!("vcs-core: implement SqliteStateStore::get_state_node")
    }

    fn list_state_nodes(&self, _workspace_id: Option<&str>) -> Result<Vec<StateNode>> {
        unimplemented!("vcs-core: implement SqliteStateStore::list_state_nodes")
    }

    fn list_ready_queue(&self) -> Result<Vec<StateNode>> {
        unimplemented!("vcs-core: implement SqliteStateStore::list_ready_queue")
    }

    fn update_state_verification(
        &self,
        _state_id: &str,
        _state: &VerificationState,
    ) -> Result<()> {
        unimplemented!("vcs-core: implement SqliteStateStore::update_state_verification")
    }

    fn record_verification_run(&self, _run: &VerificationRunRecord) -> Result<()> {
        unimplemented!("vcs-core: implement SqliteStateStore::record_verification_run")
    }

    fn list_verification_runs(&self, _state_id: Option<&str>) -> Result<Vec<VerificationRunRecord>> {
        unimplemented!("vcs-core: implement SqliteStateStore::list_verification_runs")
    }

    fn insert_handoff_brief(&self, _brief: &HandoffBrief) -> Result<()> {
        unimplemented!("vcs-core: implement SqliteStateStore::insert_handoff_brief")
    }

    fn insert_message(&self, _msg: &AgentMessage) -> Result<()> {
        unimplemented!("vcs-core: implement SqliteStateStore::insert_message")
    }

    fn list_messages(&self, _channel: Option<&str>) -> Result<Vec<AgentMessage>> {
        unimplemented!("vcs-core: implement SqliteStateStore::list_messages")
    }

    fn upsert_semantic_lease(&self, _lease: &SemanticLease) -> Result<()> {
        unimplemented!("vcs-core: implement SqliteStateStore::upsert_semantic_lease")
    }

    fn list_semantic_leases(&self) -> Result<Vec<SemanticLease>> {
        unimplemented!("vcs-core: implement SqliteStateStore::list_semantic_leases")
    }

    fn get_meta(&self, _key: &str) -> Result<Option<String>> {
        unimplemented!("vcs-core: implement SqliteStateStore::get_meta")
    }

    fn set_meta(&self, _key: &str, _value: &str) -> Result<()> {
        unimplemented!("vcs-core: implement SqliteStateStore::set_meta")
    }
}
