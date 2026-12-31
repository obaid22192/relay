pub mod adapters;
pub mod handoff;
pub mod manager;
pub mod process;

pub use adapters::{
    adapter_for_cli, carry_extra_args, confinement_of, materialize_ephemeral_configs,
    permission_mode_args, AntigravityAdapter, ClaudeAdapter, EphemeralConfigFiles,
    GenericPtyAdapter, PtySession, AGY_CONFINE_ENV,
};
pub use handoff::{compile_handoff_brief, validate_handoff_brief};
pub use manager::{RuntimeManager, Successor};
pub use process::{
    detach_from_terminal, is_pid_alive, ChildLineReader, ChildStdinWriter, ManagedChild,
    ProcessTreeGuard,
};
