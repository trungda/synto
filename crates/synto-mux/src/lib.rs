//! Terminal backends synto hosts agents in.
//!
//! Agents run as ordinary interactive programs, each in a terminal a backend
//! keeps alive; synto only spawns, observes, messages, shows and kills those
//! terminals. The [`Mux`] trait is everything the rest of synto knows about a
//! backend: terminals are named by opaque [`TermRef`]s, and dashboards (where
//! a person looks at them) by opaque names. [`Tmux`] is the only backend
//! today.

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
    /// The backend is missing or too old; the message says how to install it.
    #[error("{0}")]
    Unavailable(String),
}

pub type Result<T> = std::result::Result<T, MuxError>;

/// Names one terminal a backend runs. Only the backend that issued it
/// interprets it; everyone else stores and compares it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TermRef(String);

impl TermRef {
    pub fn new(id: impl Into<String>) -> Self {
        TermRef(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for TermRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// What to run in a new terminal.
#[derive(Debug, Clone)]
pub struct SpawnSpec<'a> {
    /// Name a person sees for it (e.g. in a status bar).
    pub name: &'a str,
    pub dir: &'a Path,
    /// Shell command line, run through the user's shell.
    pub command: &'a str,
    pub env: &'a [(String, String)],
}

/// Liveness snapshot of one terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TermInfo {
    pub term: TermRef,
    /// Its process exited but the terminal is kept open.
    pub dead: bool,
    /// Foreground command currently running in it.
    pub current_command: String,
}

/// How many of a dashboard's workers are in each state that matters, for
/// [`Mux::set_status`] to show however the backend can.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Summary {
    /// Waiting for the person (a permission prompt, a question).
    pub waiting: usize,
    pub running: usize,
    pub idle: usize,
}

pub trait Mux {
    fn spawn(&self, spec: &SpawnSpec<'_>) -> Result<TermRef>;
    /// The terminal called `name`, started running `command` if missing.
    fn ensure_term(&self, name: &str, command: &str) -> Result<TermRef>;
    /// All of synto's terminals (empty if the backend runs none).
    fn terms(&self) -> Result<Vec<TermInfo>>;
    /// Identifies the running backend instance (`None` if none is running).
    /// Terminal references are only unique within one instance, so callers
    /// pair them with this.
    fn instance(&self) -> Result<Option<String>>;
    /// [`Mux::instance`] and [`Mux::terms`] together; backends override it
    /// to answer both at once.
    fn live_terms(&self) -> Result<(Option<String>, Vec<TermInfo>)> {
        Ok((self.instance()?, self.terms()?))
    }
    /// The last `lines` lines of the terminal's screen and scrollback.
    fn capture(&self, term: &TermRef, lines: usize) -> Result<String>;
    /// Pastes `text` into the terminal and presses Enter.
    fn send_text(&self, term: &TermRef, text: &str) -> Result<()>;
    fn kill(&self, term: &TermRef) -> Result<()>;
    /// For a dashboard program: puts `text` on the clipboard of the person
    /// looking at it.
    fn copy(&self, text: &str) -> Result<()>;

    /// Starts a dashboard: a place of its own where one person looks at
    /// terminals, running `command(name)` (the dashboard program) and in
    /// `dir`. With `status_line`, it shows [`Mux::set_status`] text and the
    /// keys back to the dashboard. Returns the dashboard's name.
    fn new_dashboard(
        &self,
        dir: &Path,
        command: &dyn Fn(&str) -> String,
        status_line: bool,
    ) -> Result<String>;
    /// Takes this terminal to `dashboard`: either done (`None`), or the
    /// command to run in this terminal, which returns when the person
    /// leaves.
    fn enter_dashboard(&self, dashboard: &str) -> Result<Option<Command>>;
    /// Ends `dashboard`; the terminals it showed keep running.
    fn close_dashboard(&self, dashboard: &str) -> Result<()>;
    /// Makes `shown` reachable from `dashboard` and `hidden` not; other
    /// terminals (e.g. a shell opened from it) are left as they are.
    fn sync_dashboard(&self, dashboard: &str, shown: &[TermRef], hidden: &[TermRef]) -> Result<()>;
    /// Shows `term` in `dashboard`.
    fn show(&self, dashboard: &str, term: &TermRef) -> Result<()>;
    /// Sets the workers' summary `dashboard` shows (see [`Mux::new_dashboard`]).
    fn set_status(&self, dashboard: &str, summary: &Summary) -> Result<()>;
    /// For a dashboard program: the keys that bring the person back to it
    /// (e.g. `Ctrl-b 0`), if the backend has any.
    fn back_keys(&self) -> Option<String>;
    /// For a dashboard program: whether the person is looking at it right
    /// now (`None` if the backend can't tell).
    fn dashboard_visible(&self) -> Option<bool>;
}
