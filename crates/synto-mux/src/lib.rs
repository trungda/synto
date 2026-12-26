//! Terminal-multiplexer abstraction synto uses to host agents.
//!
//! Agents run as ordinary interactive programs inside multiplexer panes; synto
//! only spawns, observes, messages, focuses and kills those panes. [`Tmux`] is
//! the only backend today; the [`Mux`] trait keeps the rest of synto (and its
//! tests) independent of it.

mod tmux;

use std::path::Path;
use std::process::Command;

pub use tmux::{MIN_TMUX_VERSION, Tmux};

#[derive(Debug, thiserror::Error)]
pub enum MuxError {
    #[error("failed to run `{cmd}`: {source}")]
    Spawn {
        cmd: String,
        #[source]
        source: std::io::Error,
    },
    #[error("`{cmd}` failed: {stderr}")]
    Failed { cmd: String, stderr: String },
    #[error("unexpected output from `{cmd}`: {output}")]
    Parse { cmd: String, output: String },
    /// tmux is missing or too old; the message says how to install it.
    #[error("{0}")]
    Unavailable(String),
}

pub type Result<T> = std::result::Result<T, MuxError>;

/// Identifies a spawned pane and the window that holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneRef {
    pub window: String,
    pub pane: String,
}

/// What to run in a new pane.
#[derive(Debug, Clone)]
pub struct SpawnSpec<'a> {
    /// Window name shown in the multiplexer's status bar.
    pub name: &'a str,
    pub dir: &'a Path,
    /// Shell command line, run through the user's shell.
    pub command: &'a str,
    pub env: &'a [(String, String)],
}

/// Liveness snapshot of one pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneInfo {
    pub window: String,
    pub pane: String,
    /// The pane's process exited but the pane is kept open.
    pub dead: bool,
    /// Foreground command currently running in the pane.
    pub current_command: String,
    /// The pane's window is the current one of an attached session, so
    /// someone may be looking at it.
    pub visible: bool,
}

pub trait Mux {
    fn spawn(&self, spec: &SpawnSpec<'_>) -> Result<PaneRef>;
    /// The window called `name` in synto's session, created running `command`
    /// (as the session's first window if the session is new) if missing.
    fn ensure_window(&self, name: &str, command: &str) -> Result<PaneRef>;
    /// All panes in synto's session (empty if the session doesn't exist).
    fn panes(&self) -> Result<Vec<PaneInfo>>;
    /// Identifies the running server (`None` if none is running). Pane ids
    /// are only unique within one server, so callers pair them with this.
    fn server_id(&self) -> Result<Option<String>>;
    /// [`Mux::server_id`] and [`Mux::panes`] together; backends override it
    /// to answer both in one round trip.
    fn live_panes(&self) -> Result<(Option<String>, Vec<PaneInfo>)> {
        Ok((self.server_id()?, self.panes()?))
    }
    /// The last `lines` lines of the pane's screen and scrollback.
    fn capture(&self, pane: &str, lines: usize) -> Result<String>;
    /// Pastes `text` into the pane and presses Enter.
    fn send_text(&self, pane: &PaneRef, text: &str) -> Result<()>;
    fn kill(&self, pane: &PaneRef) -> Result<()>;
    /// Makes the pane the active one in its window and session.
    fn select(&self, pane: &PaneRef) -> Result<()>;
    /// When synto itself runs inside this multiplexer, switches the current
    /// client to the pane and returns `true`. Returns `false` otherwise; the
    /// caller should then run [`Mux::attach_command`].
    fn switch_to(&self, pane: &PaneRef) -> Result<bool>;
    /// Command that attaches the user's terminal to synto's session.
    fn attach_command(&self) -> Command;
}
