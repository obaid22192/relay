pub mod adapters;
pub mod handoff;
pub mod manager;
pub mod process;

pub use adapters::{
    adapter_for_cli, materialize_ephemeral_configs, permission_mode_args, AntigravityAdapter,
    ClaudeAdapter, EphemeralConfigFiles, GenericPtyAdapter, PtySession, AGY_CONFINE_ENV,
};
pub use handoff::{compile_handoff_brief, validate_handoff_brief};
pub use manager::RuntimeManager;
pub use process::{
    is_pid_alive, ChildLineReader, ChildStdinWriter, ManagedChild, ProcessTreeGuard,
};
