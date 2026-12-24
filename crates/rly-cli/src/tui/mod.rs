//! `rly tui`: a live dashboard over `rlyd`'s HTTP and WebSocket API.
//!
//! `model` is the state, `view` draws it, `keys` turns input into requests, `net` talks to the
//! daemon and `app` owns the terminal.

mod app;
#[cfg(test)]
mod fixture;
mod graph;
mod keys;
mod model;
mod net;
mod view;

pub use app::{run, snapshot};
#[cfg(test)]
pub use fixture::busy_status;
pub use view::{Theme, KEYS_HELP};
