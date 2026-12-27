//! SQLite-backed runtime state for synto: workers, their event log and their
//! pull requests.
//!
//! Every synto process (the TUI, CLI commands, and the short-lived hook
//! processes agents spawn) opens the same database file, so connections are
//! opened in WAL mode with a busy timeout to tolerate concurrent writers.

mod model;
mod schema;
mod store;

pub use model::{Caps, Event, HandleSpec, Location, NewWorker, Pr, SessionInfo, Status, Worker};
pub use store::{Store, StoreError, now_millis};
