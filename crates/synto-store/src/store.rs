use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, ErrorCode, OptionalExtension, Row, params};

use crate::model::{Caps, Event, HandleSpec, Location, NewTask, Pr, Status, Task};
use crate::schema::MIGRATIONS;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("task `{0}` already exists")]
    TaskExists(String),
    #[error("task `{0}` not found")]
    TaskNotFound(String),
    #[error("{running} tasks are running (limits.max_running = {max})")]
    TooManyRunning { running: usize, max: usize },
    #[error("`{parent}` already has {children} running children (limits.max_children = {max})")]
    TooManyChildren {
        parent: String,
        children: usize,
        max: usize,
    },
    #[error("corrupt row: {0}")]
    Corrupt(String),
}

pub type Result<T> = std::result::Result<T, StoreError>;

/// Milliseconds since the Unix epoch.
pub fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

const TASK_COLUMNS: &str = "id, handle, title, project, agent, dir, task_dir, repo, branch, \
                            base_ref, tmux_window, tmux_pane, status, exit_code, session_id, \
                            transcript_path, parent_id, created_at, updated_at, tmux_server";

/// Handle to the synto database.
pub struct Store {
    conn: Connection,
}

impl Store {
    /// Opens (creating if needed) the database at `path` and runs migrations.
    pub fn open(path: &Path) -> Result<Self> {
        Self::init(Connection::open(path)?)
    }

    /// Opens a private in-memory database (tests).
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.busy_timeout(Duration::from_secs(5))?;
        // `journal_mode` returns a row, so it can't go through `execute`.
        conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))?;
        conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA synchronous = NORMAL;")?;
        let mut store = Store { conn };
        store.migrate()?;
        Ok(store)
    }

    fn migrate(&mut self) -> Result<()> {
        let version: i64 = self
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))?;
        for (index, sql) in MIGRATIONS.iter().enumerate().skip(version as usize) {
            let tx = self.conn.transaction()?;
            tx.execute_batch(sql)?;
            tx.pragma_update(None, "user_version", index as i64 + 1)?;
            tx.commit()?;
        }
        Ok(())
    }

    /// Inserts a task in `starting` state and assigns its id and handle.
    pub fn insert_task(&self, task: &NewTask) -> Result<Task> {
        // IMMEDIATE takes the write lock up front, so concurrent inserts
        // can't both pick the same next id.
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = self.insert_locked(task);
        let end = if result.is_ok() { "COMMIT" } else { "ROLLBACK" };
        self.conn.execute_batch(end)?;
        let id = result?;
        self.require_task(id)
    }

    fn insert_locked(&self, task: &NewTask) -> Result<i64> {
        if let Some(caps) = task.caps {
            self.check_caps(caps, task.parent_id)?;
        }
        let last: i64 = self
            .conn
            .query_row(
                "SELECT seq FROM sqlite_sequence WHERE name = 'tasks'",
                [],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(0);
        let id = last + 1;
        let handle = match &task.handle {
            HandleSpec::Exact(handle) => handle.clone(),
            HandleSpec::Prefix(prefix) => format!("{prefix}-{id}"),
        };
        let now = now_millis();
        let inserted = self.conn.execute(
            "INSERT INTO tasks (id, handle, title, project, agent, dir, task_dir, status, \
             session_id, parent_id, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, '', '', ?6, ?7, ?8, ?9, ?9)",
            params![
                id,
                handle,
                task.title,
                task.project,
                task.agent,
                Status::Starting.as_str(),
                task.session_id,
                task.parent_id,
                now,
            ],
        );
        match inserted {
            Ok(_) => Ok(id),
            Err(rusqlite::Error::SqliteFailure(err, _))
                if err.code == ErrorCode::ConstraintViolation =>
            {
                Err(StoreError::TaskExists(handle))
            }
            Err(err) => Err(err.into()),
        }
    }

    /// Fails if inserting one more live task would exceed `caps`. Runs under
    /// the insert's write lock, so the counts include every committed insert.
    fn check_caps(&self, caps: Caps, parent_id: Option<i64>) -> Result<()> {
        let live = live_statuses();
        let running: i64 = self.conn.query_row(
            &format!("SELECT COUNT(*) FROM tasks WHERE status IN ({live})"),
            [],
            |row| row.get(0),
        )?;
        let running = running as usize;
        if running >= caps.max_running {
            return Err(StoreError::TooManyRunning {
                running,
                max: caps.max_running,
            });
        }
        let Some(parent_id) = parent_id else {
            return Ok(());
        };
        let children: i64 = self.conn.query_row(
            &format!("SELECT COUNT(*) FROM tasks WHERE parent_id = ?1 AND status IN ({live})"),
            params![parent_id],
            |row| row.get(0),
        )?;
        let children = children as usize;
        if children >= caps.max_children {
            let parent = self
                .get_task(parent_id)?
                .map_or_else(|| parent_id.to_string(), |p| p.handle);
            return Err(StoreError::TooManyChildren {
                parent,
                children,
                max: caps.max_children,
            });
        }
        Ok(())
    }

    pub fn get_task(&self, id: i64) -> Result<Option<Task>> {
        self.query_task("id = ?1", params![id])
    }

    pub fn get_by_handle(&self, handle: &str) -> Result<Option<Task>> {
        self.query_task("handle = ?1", params![handle])
    }

    fn query_task(&self, condition: &str, params: &[&dyn rusqlite::ToSql]) -> Result<Option<Task>> {
        self.conn
            .query_row(
                &format!("SELECT {TASK_COLUMNS} FROM tasks WHERE {condition}"),
                params,
                task_from_row,
            )
            .optional()?
            .transpose()
    }

    pub fn require_task(&self, id: i64) -> Result<Task> {
        self.get_task(id)?
            .ok_or_else(|| StoreError::TaskNotFound(id.to_string()))
    }

    /// Looks a task up by numeric id (`12`) or handle (`survey-hnsw-12`).
    pub fn find(&self, key: &str) -> Result<Task> {
        let by_id = match key.parse::<i64>() {
            Ok(id) => self.get_task(id)?,
            Err(_) => None,
        };
        match by_id {
            Some(task) => Ok(task),
            None => self
                .get_by_handle(key)?
                .ok_or_else(|| StoreError::TaskNotFound(key.to_owned())),
        }
    }

    /// All tasks, oldest first.
    pub fn list_tasks(&self) -> Result<Vec<Task>> {
        let mut stmt = self
            .conn
            .prepare(&format!("SELECT {TASK_COLUMNS} FROM tasks ORDER BY id"))?;
        let rows = stmt.query_map([], task_from_row)?;
        rows.map(|row| row?).collect()
    }

    pub fn set_location(&self, id: i64, location: &Location) -> Result<()> {
        self.update(
            id,
            "dir = ?2, task_dir = ?3, repo = ?4, branch = ?5, base_ref = ?6",
            params![
                id,
                location.dir,
                location.task_dir,
                location.repo,
                location.branch,
                location.base_ref,
                now_millis()
            ],
        )
    }

    pub fn set_title(&self, id: i64, title: Option<&str>) -> Result<()> {
        self.update(id, "title = ?2", params![id, title, now_millis()])
    }

    /// Records the task's pane and the tmux server it lives on.
    pub fn set_tmux(&self, id: i64, window: &str, pane: &str, server: Option<&str>) -> Result<()> {
        self.update(
            id,
            "tmux_window = ?2, tmux_pane = ?3, tmux_server = ?4",
            params![id, window, pane, server, now_millis()],
        )
    }

    pub fn set_tmux_server(&self, id: i64, server: &str) -> Result<()> {
        self.update(id, "tmux_server = ?2", params![id, server, now_millis()])
    }

    pub fn set_status(&self, id: i64, status: Status, exit_code: Option<i64>) -> Result<()> {
        self.update(
            id,
            "status = ?2, exit_code = ?3",
            params![id, status.as_str(), exit_code, now_millis()],
        )
    }

    /// Records the agent's session identity, keeping existing values when
    /// `None` is passed.
    pub fn set_session(
        &self,
        id: i64,
        session_id: Option<&str>,
        transcript_path: Option<&str>,
    ) -> Result<()> {
        self.update(
            id,
            "session_id = COALESCE(?2, session_id), \
             transcript_path = COALESCE(?3, transcript_path)",
            params![id, session_id, transcript_path, now_millis()],
        )
    }

    /// `assignments` uses `?1` for the id and the last parameter for
    /// `updated_at`.
    fn update(&self, id: i64, assignments: &str, params: &[&dyn rusqlite::ToSql]) -> Result<()> {
        let last = params.len();
        let changed = self.conn.execute(
            &format!("UPDATE tasks SET {assignments}, updated_at = ?{last} WHERE id = ?1"),
            params,
        )?;
        if changed == 0 {
            return Err(StoreError::TaskNotFound(id.to_string()));
        }
        Ok(())
    }

    /// Records a PR for the task; `true` if it was new.
    pub fn add_pr(&self, task_id: i64, url: &str, repo: &str, number: i64) -> Result<bool> {
        let now = now_millis();
        let added = self.conn.execute(
            "INSERT OR IGNORE INTO prs (task_id, url, repo, number, found_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
            params![task_id, url, repo, number, now],
        )?;
        Ok(added > 0)
    }

    /// Stores what `gh` last said about the PR at `url`, for every task that
    /// recorded it.
    pub fn set_pr_state(
        &self,
        url: &str,
        title: Option<&str>,
        state: Option<&str>,
        checks: Option<&str>,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE prs SET title = ?2, state = ?3, checks = ?4, updated_at = ?5 WHERE url = ?1",
            params![url, title, state, checks, now_millis()],
        )?;
        Ok(())
    }

    /// The task's PRs, oldest first.
    pub fn prs(&self, task_id: i64) -> Result<Vec<Pr>> {
        self.query_prs("WHERE task_id = ?1", [task_id])
    }

    /// Every task's PRs, oldest first.
    pub fn all_prs(&self) -> Result<Vec<Pr>> {
        self.query_prs("", [])
    }

    fn query_prs(&self, filter: &str, params: impl rusqlite::Params) -> Result<Vec<Pr>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT task_id, url, repo, number, title, state, checks, found_at FROM prs \
             {filter} ORDER BY found_at, id"
        ))?;
        let prs = stmt
            .query_map(params, |row| {
                Ok(Pr {
                    task_id: row.get(0)?,
                    url: row.get(1)?,
                    repo: row.get(2)?,
                    number: row.get(3)?,
                    title: row.get(4)?,
                    state: row.get(5)?,
                    checks: row.get(6)?,
                    found_at: row.get(7)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(prs)
    }

    pub fn delete_task(&self, id: i64) -> Result<()> {
        let changed = self.conn.execute("DELETE FROM tasks WHERE id = ?1", [id])?;
        if changed == 0 {
            return Err(StoreError::TaskNotFound(id.to_string()));
        }
        Ok(())
    }

    pub fn record_event(
        &self,
        task_id: i64,
        source: &str,
        kind: &str,
        payload: Option<&str>,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO events (task_id, ts, source, kind, payload) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![task_id, now_millis(), source, kind, payload],
        )?;
        Ok(())
    }

    /// The most recent `limit` events for a task, newest first.
    pub fn recent_events(&self, task_id: i64, limit: usize) -> Result<Vec<Event>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, task_id, ts, source, kind, payload FROM events \
             WHERE task_id = ?1 ORDER BY ts DESC, id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![task_id, limit as i64], |row| {
            Ok(Event {
                id: row.get(0)?,
                task_id: row.get(1)?,
                ts: row.get(2)?,
                source: row.get(3)?,
                kind: row.get(4)?,
                payload: row.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

fn task_from_row(row: &Row<'_>) -> rusqlite::Result<Result<Task>> {
    let status: String = row.get(12)?;
    let status = match status.parse::<Status>() {
        Ok(status) => status,
        Err(err) => return Ok(Err(StoreError::Corrupt(err))),
    };
    Ok(Ok(Task {
        id: row.get(0)?,
        handle: row.get(1)?,
        title: row.get(2)?,
        project: row.get(3)?,
        agent: row.get(4)?,
        dir: row.get(5)?,
        task_dir: row.get(6)?,
        repo: row.get(7)?,
        branch: row.get(8)?,
        base_ref: row.get(9)?,
        tmux_window: row.get(10)?,
        tmux_pane: row.get(11)?,
        status,
        exit_code: row.get(13)?,
        session_id: row.get(14)?,
        transcript_path: row.get(15)?,
        parent_id: row.get(16)?,
        created_at: row.get(17)?,
        updated_at: row.get(18)?,
        tmux_server: row.get(19)?,
    }))
}

/// `'starting', 'running', ...`: the live statuses as an SQL list.
fn live_statuses() -> String {
    Status::ALL
        .into_iter()
        .filter(|status| status.is_live())
        .map(|status| format!("'{}'", status.as_str()))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_task(prefix: &str) -> NewTask {
        NewTask {
            handle: HandleSpec::Prefix(prefix.to_owned()),
            agent: "claude".to_owned(),
            ..Default::default()
        }
    }

    #[test]
    fn assigns_ids_and_handles() {
        let store = Store::open_in_memory().unwrap();
        let a = store.insert_task(&new_task("survey-hnsw")).unwrap();
        let b = store.insert_task(&new_task("task")).unwrap();
        assert_eq!((a.id, a.handle.as_str()), (1, "survey-hnsw-1"));
        assert_eq!((b.id, b.handle.as_str()), (2, "task-2"));
        assert_eq!(a.status, Status::Starting);
        assert_eq!(a.name(), "survey-hnsw-1");

        let exact = NewTask {
            handle: HandleSpec::Exact("mine".to_owned()),
            ..new_task("")
        };
        assert_eq!(store.insert_task(&exact).unwrap().handle, "mine");
        assert!(matches!(
            store.insert_task(&exact),
            Err(StoreError::TaskExists(handle)) if handle == "mine"
        ));
        // A failed insert releases the write lock.
        assert_eq!(store.insert_task(&new_task("x")).unwrap().handle, "x-4");
    }

    #[test]
    fn caps_count_live_tasks_and_children() {
        let store = Store::open_in_memory().unwrap();
        let caps = Caps {
            max_running: 3,
            max_children: 1,
        };
        let capped = |parent_id| NewTask {
            caps: Some(caps),
            parent_id,
            ..new_task("t")
        };
        let root = store.insert_task(&capped(None)).unwrap();
        store.insert_task(&capped(Some(root.id))).unwrap();
        assert!(matches!(
            store.insert_task(&capped(Some(root.id))),
            Err(StoreError::TooManyChildren {
                children: 1,
                max: 1,
                ..
            })
        ));
        store.insert_task(&capped(None)).unwrap();
        assert!(matches!(
            store.insert_task(&capped(None)),
            Err(StoreError::TooManyRunning { running: 3, max: 3 })
        ));
        // Finished tasks don't count.
        store.set_status(root.id, Status::Exited, Some(0)).unwrap();
        store.insert_task(&capped(None)).unwrap();
    }

    #[test]
    fn caps_hold_under_concurrent_inserts() {
        const THREADS: usize = 8;
        const MAX: usize = 3;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("synto.db");
        Store::open(&path).unwrap();
        let barrier = std::sync::Barrier::new(THREADS);
        let inserted = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..THREADS)
                .map(|_| {
                    scope.spawn(|| {
                        let store = Store::open(&path).unwrap();
                        barrier.wait();
                        store.insert_task(&NewTask {
                            caps: Some(Caps {
                                max_running: MAX,
                                max_children: MAX,
                            }),
                            ..new_task("t")
                        })
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .filter(|result| match result {
                    Ok(_) => true,
                    Err(StoreError::TooManyRunning { .. }) => false,
                    Err(err) => panic!("unexpected error: {err}"),
                })
                .count()
        });
        assert_eq!(inserted, MAX);
        assert_eq!(Store::open(&path).unwrap().list_tasks().unwrap().len(), MAX);
    }

    #[test]
    fn ids_are_never_reused() {
        let store = Store::open_in_memory().unwrap();
        store.insert_task(&new_task("a")).unwrap();
        let b = store.insert_task(&new_task("b")).unwrap();
        store.delete_task(b.id).unwrap();
        assert_eq!(store.insert_task(&new_task("c")).unwrap().handle, "c-3");
    }

    #[test]
    fn find_by_id_or_handle() {
        let store = Store::open_in_memory().unwrap();
        let task = store.insert_task(&new_task("survey")).unwrap();
        assert_eq!(store.find("1").unwrap().id, task.id);
        assert_eq!(store.find("survey-1").unwrap().id, task.id);
        assert!(matches!(
            store.find("nope"),
            Err(StoreError::TaskNotFound(_))
        ));
        assert!(matches!(store.find("99"), Err(StoreError::TaskNotFound(_))));
    }

    #[test]
    fn updates_location_status_title_tmux_and_session() {
        let store = Store::open_in_memory().unwrap();
        let id = store.insert_task(&new_task("a")).unwrap().id;
        store
            .set_location(
                id,
                &Location {
                    dir: "/w".to_owned(),
                    task_dir: "/t".to_owned(),
                    branch: Some("synto/a-1".to_owned()),
                    ..Default::default()
                },
            )
            .unwrap();
        store.set_title(id, Some("Survey")).unwrap();
        store.set_tmux(id, "@1", "%1", Some("123:456")).unwrap();
        store.set_status(id, Status::Exited, Some(2)).unwrap();
        store.set_session(id, Some("sid"), None).unwrap();
        store.set_session(id, None, Some("/t.jsonl")).unwrap();

        let task = store.require_task(id).unwrap();
        assert_eq!((task.dir.as_str(), task.task_dir.as_str()), ("/w", "/t"));
        assert_eq!(task.branch.as_deref(), Some("synto/a-1"));
        assert_eq!(task.name(), "Survey");
        assert_eq!(task.tmux_pane.as_deref(), Some("%1"));
        assert_eq!(task.tmux_server.as_deref(), Some("123:456"));
        assert_eq!((task.status, task.exit_code), (Status::Exited, Some(2)));
        assert_eq!(task.session_id.as_deref(), Some("sid"));
        assert_eq!(task.transcript_path.as_deref(), Some("/t.jsonl"));
        assert!(matches!(
            store.set_status(99, Status::Idle, None),
            Err(StoreError::TaskNotFound(_))
        ));
    }

    #[test]
    fn events_are_newest_first_and_cascade() {
        let store = Store::open_in_memory().unwrap();
        let id = store.insert_task(&new_task("a")).unwrap().id;
        for kind in ["start", "running", "idle"] {
            store.record_event(id, "hook", kind, None).unwrap();
        }
        let kinds: Vec<_> = store
            .recent_events(id, 2)
            .unwrap()
            .into_iter()
            .map(|e| e.kind)
            .collect();
        assert_eq!(kinds, ["idle", "running"]);

        store.delete_task(id).unwrap();
        assert!(store.recent_events(id, 10).unwrap().is_empty());
    }

    #[test]
    fn reopening_a_file_keeps_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("synto.db");
        Store::open(&path)
            .unwrap()
            .insert_task(&new_task("a"))
            .unwrap();
        let store = Store::open(&path).unwrap();
        assert!(store.get_by_handle("a-1").unwrap().is_some());
    }

    #[test]
    fn prs_are_recorded_once_updated_and_deleted_with_the_task() {
        let store = Store::open_in_memory().unwrap();
        let new = |handle: &str| {
            store
                .insert_task(&NewTask {
                    handle: HandleSpec::Exact(handle.to_owned()),
                    agent: "claude".to_owned(),
                    ..Default::default()
                })
                .unwrap()
                .id
        };
        let (a, b) = (new("a"), new("b"));
        let url = "https://github.example.com/o/r/pull/7";
        assert!(store.add_pr(a, url, "github.example.com/o/r", 7).unwrap());
        assert!(!store.add_pr(a, url, "github.example.com/o/r", 7).unwrap());
        assert!(store.add_pr(b, url, "github.example.com/o/r", 7).unwrap());
        store
            .set_pr_state(url, Some("Fix it"), Some("OPEN"), Some("passing"))
            .unwrap();
        let prs = store.prs(a).unwrap();
        assert_eq!(prs.len(), 1);
        assert_eq!(
            (
                prs[0].number,
                prs[0].title.as_deref(),
                prs[0].state.as_deref()
            ),
            (7, Some("Fix it"), Some("OPEN"))
        );
        assert_eq!(store.prs(b).unwrap()[0].checks.as_deref(), Some("passing"));
        store.delete_task(a).unwrap();
        assert!(store.prs(a).unwrap().is_empty());
        assert_eq!(store.all_prs().unwrap().len(), 1);
    }
}
