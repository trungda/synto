use std::fmt;
use std::str::FromStr;

/// Lifecycle state of a worker, as shown in the dashboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Status {
    /// Pane created, agent not yet reported in.
    Starting,
    /// Agent is working on a turn.
    Running,
    /// Agent is blocked on the user (permission prompt, question).
    Waiting,
    /// Agent finished its turn and is waiting for the next prompt.
    Idle,
    /// Agent process exited; the pane may still be open on a shell.
    Exited,
    /// Pane disappeared without the agent reporting an exit.
    Killed,
}

impl Status {
    pub const ALL: [Status; 6] = [
        Status::Starting,
        Status::Running,
        Status::Waiting,
        Status::Idle,
        Status::Exited,
        Status::Killed,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Status::Starting => "starting",
            Status::Running => "running",
            Status::Waiting => "waiting",
            Status::Idle => "idle",
            Status::Exited => "exited",
            Status::Killed => "killed",
        }
    }

    /// Whether the agent process is (believed to be) still alive.
    pub fn is_live(self) -> bool {
        matches!(
            self,
            Status::Starting | Status::Running | Status::Waiting | Status::Idle
        )
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Status {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Status::ALL
            .into_iter()
            .find(|status| status.as_str() == s)
            .ok_or_else(|| format!("unknown status `{s}`"))
    }
}

/// A worker row: one agent running in one directory in one terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worker {
    /// Internal identity, assigned by SQLite.
    pub id: i64,
    /// Stable name for paths, branches and terminals (`survey-hnsw-12`).
    pub handle: String,
    /// Editable display name; `None` shows the handle.
    pub title: Option<String>,
    /// The synto session the worker belongs to (see [`SessionInfo`]).
    pub session: String,
    pub project: Option<String>,
    pub agent: String,
    /// Working directory the agent runs in (worktree or scratch dir).
    pub dir: String,
    /// synto's own per-worker directory (prompt, outputs, agent settings).
    pub worker_dir: String,
    pub repo: Option<String>,
    pub branch: Option<String>,
    pub base_ref: Option<String>,
    /// The terminal the agent runs in, as the terminal backend names it.
    pub term: Option<String>,
    /// The backend instance holding the terminal (`None` until it first
    /// runs).
    pub term_instance: Option<String>,
    pub status: Status,
    pub exit_code: Option<i64>,
    pub session_id: Option<String>,
    pub transcript_path: Option<String>,
    pub parent_id: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
    /// When the refresh now running started (Unix ms), if one is.
    pub refreshing_since: Option<i64>,
}

impl Worker {
    /// What to show for the worker: its title, else its handle.
    pub fn name(&self) -> &str {
        self.title.as_deref().unwrap_or(&self.handle)
    }
}

/// How a new worker's handle is chosen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandleSpec {
    /// Use exactly this handle.
    Exact(String),
    /// `<prefix>-<id>`, e.g. `survey-hnsw-12`.
    Prefix(String),
}

impl Default for HandleSpec {
    fn default() -> Self {
        HandleSpec::Prefix("worker".to_owned())
    }
}

/// Fields supplied when creating a worker. Its directory is recorded later with
/// [`crate::Store::set_location`], once the handle is known.
#[derive(Debug, Clone, Default)]
pub struct NewWorker {
    pub handle: HandleSpec,
    pub title: Option<String>,
    pub project: Option<String>,
    pub agent: String,
    pub session_id: Option<String>,
    pub parent_id: Option<i64>,
    /// The synto session to add the worker to; `None` starts a new one with
    /// the lowest free number as its name, in the insert's transaction.
    pub session: Option<String>,
    /// Caps checked in the same transaction as the insert, so concurrent
    /// inserts can't all see room for one more worker. `None` skips them.
    pub caps: Option<Caps>,
}

/// Most live workers allowed when inserting a new one (see [`NewWorker::caps`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caps {
    /// Live workers overall.
    pub max_running: usize,
    /// Live children of the new worker's parent.
    pub max_children: usize,
}

/// A synto session: a group of workers one dashboard shows, like a tmux
/// session. It exists while it has workers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub name: String,
    pub workers: usize,
    /// Workers believed alive (see [`Status::is_live`]).
    pub live: usize,
    /// Latest `updated_at` of its workers (Unix ms).
    pub active_at: i64,
}

/// Where a worker runs.
#[derive(Debug, Clone, Default)]
pub struct Location {
    pub dir: String,
    pub worker_dir: String,
    pub repo: Option<String>,
    pub branch: Option<String>,
    pub base_ref: Option<String>,
}

/// A pull request recorded for a worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pr {
    pub worker_id: i64,
    pub url: String,
    /// `host/owner/name`.
    pub repo: String,
    pub number: i64,
    pub title: Option<String>,
    /// `OPEN`, `MERGED` or `CLOSED`, once fetched.
    pub state: Option<String>,
    /// `passing`, `failing`, `pending`, or `None` without checks.
    pub checks: Option<String>,
    pub found_at: i64,
}

/// One entry of a worker's append-only event log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub id: i64,
    pub worker_id: i64,
    pub ts: i64,
    /// Who produced the event: `hook`, `synto`, `user`.
    pub source: String,
    pub kind: String,
    pub payload: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_round_trips_through_str() {
        for status in Status::ALL {
            assert_eq!(status.as_str().parse::<Status>(), Ok(status));
        }
        assert!("bogus".parse::<Status>().is_err());
    }
}
