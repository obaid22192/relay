use std::path::PathBuf;
use std::sync::Arc;

use rly_core::{
    GateRunOutcome, GateStatus, GitPlumbing, PromoteCompiler, PromoteRequest, PromoteResult,
    RelayConfig, Result, ShadowGate, StateStore,
};

/// Sequential Speculative Shadow Merge Queue & Git Projection Compiler.
pub struct ShadowGateEngine {
    _repo_root: PathBuf,
    _store: Arc<dyn StateStore>,
    _git: Arc<dyn GitPlumbing>,
    _config: RelayConfig,
}

impl ShadowGateEngine {
    pub fn new(
        repo_root: impl Into<PathBuf>,
        store: Arc<dyn StateStore>,
        git: Arc<dyn GitPlumbing>,
        config: RelayConfig,
    ) -> Self {
        Self {
            _repo_root: repo_root.into(),
            _store: store,
            _git: git,
            _config: config,
        }
    }
}

impl ShadowGate for ShadowGateEngine {
    fn ensure_shadow_workspace(&self) -> Result<PathBuf> {
        unimplemented!("gate-semantic: implement ShadowGateEngine::ensure_shadow_workspace")
    }

    fn status(&self) -> Result<GateStatus> {
        unimplemented!("gate-semantic: implement ShadowGateEngine::status")
    }

    fn run_queue(&self) -> Result<GateRunOutcome> {
        unimplemented!("gate-semantic: implement ShadowGateEngine::run_queue")
    }
}

impl PromoteCompiler for ShadowGateEngine {
    fn promote(&self, _req: &PromoteRequest) -> Result<PromoteResult> {
        unimplemented!("gate-semantic: implement ShadowGateEngine::promote")
    }
}
