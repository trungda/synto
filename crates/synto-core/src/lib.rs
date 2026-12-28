//! synto's worker model: configuration, agent adapters, git worktrees and the
//! operations (create, stop, resume, remove, reconcile) the CLI and TUI share.

pub mod agent;
pub mod claude;
pub mod config;
mod error;
pub mod exe;
pub mod hook;
pub mod ops;
pub mod paths;
pub mod pr;
pub mod shell;
pub mod worktree;

pub use error::{Error, Result};
pub use ops::{NewWorkerRequest, SessionChoice, Synto};
