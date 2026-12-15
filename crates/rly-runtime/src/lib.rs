pub mod adapters;
pub mod handoff;
pub mod manager;
pub mod process;

pub use adapters::{adapter_for_cli, AntigravityAdapter, ClaudeAdapter, GenericPtyAdapter, PtySession};
pub use handoff::{compile_handoff_brief, validate_handoff_brief};
pub use manager::RuntimeManager;
pub use process::{is_pid_alive, ManagedChild, ProcessTreeGuard};
