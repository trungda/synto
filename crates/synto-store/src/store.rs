use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{
    Connection, ErrorCode, OptionalExtension, Row, Transaction, TransactionBehavior, params,
};

use crate::model::{Caps, Event, HandleSpec, Location, NewWorker, Pr, SessionInfo, Status, Worker};
use crate::schema::{SCHEMA, SCHEMA_VERSION};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("worker `{0}` already exists")]
    WorkerExists(String),
    #[error("worker `{0}` not found")]
    WorkerNotFound(String),
    #[error("{running} workers are running (limits.max_running = {max})")]
    TooManyRunning { running: usize, max: usize },
    #[error("`{parent}` already has {children} running children (limits.max_children = {max})")]
    TooManyChildren {
        parent: String,
        children: usize,
        max: usize,
    },
    #[error("corrupt row: {0}")]
    Corrupt(String),
    #[error(
        "the database has schema version {found}, this synto needs {SCHEMA_VERSION}; delete \
         synto.db (and its -wal / -shm files) to start over"
    )]
    SchemaVersion { found: i64 },
}

pub type Result<T> = std::result::Result<T, StoreError>;

/// Milliseconds since the Unix epoch.
pub fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

const WORKER_COLUMNS: &str = "id, handle, title, project, agent, dir, worker_dir, repo, branch, \
                            base_ref, term, term_instance, status, exit_code, session_id, \
                            transcript_path, parent_id, created_at, updated_at, \
                              refreshing_since, session";

/// Handle to the synto database.
pub struct Store {
    conn: Connection,
}

impl Store {
    /// Opens (creating if needed) the database at `path`.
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
        store.create_schema()?;
        Ok(store)
    }

    /// Creates the schema in a new database; refuses one made for another
    /// schema version (there are no migrations).
    fn create_schema(&mut self) -> Result<()> {
        let version: i64 = self
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))?;
        match version {
            SCHEMA_VERSION => Ok(()),
            0 => {
                let tx = self.conn.transaction()?;
                tx.execute_batch(SCHEMA)?;
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
                tx.commit()?;
                Ok(())
            }
            found => Err(StoreError::SchemaVersion { found }),
        }
    }

    /// Inserts a worker in `starting` state and assigns its id and handle.
    pub fn insert_worker(&self, worker: &NewWorker) -> Result<Worker> {
        // IMMEDIATE takes the write lock up front, so concurrent inserts
        // can't both pick the same next id.
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = self.insert_locked(worker);
        let end = if result.is_ok() { "COMMIT" } else { "ROLLBACK" };
        self.conn.execute_batch(end)?;
        let id = result?;
        self.require_worker(id)
    }

    fn insert_locked(&self, worker: &NewWorker) -> Result<i64> {
        if let Some(caps) = worker.caps {
            self.check_caps(caps, worker.parent_id)?;
        }
        let last: i64 = self
            .conn
            .query_row(
                "SELECT seq FROM sqlite_sequence WHERE name = 'workers'",
                [],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(0);
        let id = last + 1;
        let handle = match &worker.handle {
            HandleSpec::Exact(handle) => handle.clone(),
            HandleSpec::Prefix(prefix) => format!("{prefix}-{id}"),
        };
        let session = match &worker.session {
            Some(session) => session.clone(),
            None => self.free_session_name()?,
        };
        let now = now_millis();
        let inserted = self.conn.execute(
            "INSERT INTO workers (id, handle, title, project, agent, dir, worker_dir, status, \
             session_id, parent_id, created_at, updated_at, session) \
             VALUES (?1, ?2, ?3, ?4, ?5, '', '', ?6, ?7, ?8, ?9, ?9, ?10)",
            params![
                id,
                handle,
                worker.title,
                worker.project,
                worker.agent,
                Status::Starting.as_str(),
                worker.session_id,
                worker.parent_id,
                now,
                session,
            ],
        );
        match inserted {
            Ok(_) => Ok(id),
            Err(rusqlite::Error::SqliteFailure(err, _))
                if err.code == ErrorCode::ConstraintViolation =>
            {
                Err(StoreError::WorkerExists(handle))
            }
            Err(err) => Err(err.into()),
        }
    }

    /// The lowest number no session is named, as a name (`0`, `1`, ...).
    fn free_session_name(&self) -> Result<String> {
        let mut stmt = self.conn.prepare("SELECT DISTINCT session FROM workers")?;
        let taken: Vec<String> = stmt
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let free = (0..)
            .map(|n: u64| n.to_string())
            .find(|name| !taken.contains(name))
            .unwrap_or_default();
        Ok(free)
    }

    /// Every session, most recently active first.
    pub fn sessions(&self) -> Result<Vec<SessionInfo>> {
        let live = live_statuses();
        let mut stmt = self.conn.prepare(&format!(
            "SELECT session, COUNT(*), SUM(status IN ({live})), MAX(updated_at) FROM workers \
             GROUP BY session ORDER BY MAX(updated_at) DESC, MAX(id) DESC"
        ))?;
        let rows = stmt.query_map([], |row| {
            Ok(SessionInfo {
                name: row.get(0)?,
                workers: row.get::<_, i64>(1)? as usize,
                live: row.get::<_, i64>(2)? as usize,
                active_at: row.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Fails if inserting one more live worker would exceed `caps`. Runs under
    /// the insert's write lock, so the counts include every committed insert.
    fn check_caps(&self, caps: Caps, parent_id: Option<i64>) -> Result<()> {
        let live = live_statuses();
        let running: i64 = self.conn.query_row(
            &format!("SELECT COUNT(*) FROM workers WHERE status IN ({live})"),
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
            &format!("SELECT COUNT(*) FROM workers WHERE parent_id = ?1 AND status IN ({live})"),
            params![parent_id],
            |row| row.get(0),
        )?;
        let children = children as usize;
        if children >= caps.max_children {
            let parent = self
                .get_worker(parent_id)?
                .map_or_else(|| parent_id.to_string(), |p| p.handle);
            return Err(StoreError::TooManyChildren {
                parent,
                children,
                max: caps.max_children,
            });
        }
        Ok(())
    }

    pub fn get_worker(&self, id: i64) -> Result<Option<Worker>> {
        self.query_worker("id = ?1", params![id])
    }

    pub fn get_by_handle(&self, handle: &str) -> Result<Option<Worker>> {
        self.query_worker("handle = ?1", params![handle])
    }

    fn query_worker(
        &self,
        condition: &str,
        params: &[&dyn rusqlite::ToSql],
    ) -> Result<Option<Worker>> {
        self.conn
            .query_row(
                &format!("SELECT {WORKER_COLUMNS} FROM workers WHERE {condition}"),
                params,
                worker_from_row,
            )
            .optional()?
            .transpose()
    }

    pub fn require_worker(&self, id: i64) -> Result<Worker> {
        self.get_worker(id)?
            .ok_or_else(|| StoreError::WorkerNotFound(id.to_string()))
    }

    /// Looks a worker up by numeric id (`12`) or handle (`survey-hnsw-12`).
    pub fn find(&self, key: &str) -> Result<Worker> {
        let by_id = match key.parse::<i64>() {
            Ok(id) => self.get_worker(id)?,
            Err(_) => None,
        };
        match by_id {
            Some(worker) => Ok(worker),
            None => self
                .get_by_handle(key)?
                .ok_or_else(|| StoreError::WorkerNotFound(key.to_owned())),
        }
    }

    /// All workers, oldest first.
    pub fn list_workers(&self) -> Result<Vec<Worker>> {
        let mut stmt = self
            .conn
            .prepare(&format!("SELECT {WORKER_COLUMNS} FROM workers ORDER BY id"))?;
        let rows = stmt.query_map([], worker_from_row)?;
        rows.map(|row| row?).collect()
    }

    pub fn set_location(&self, id: i64, location: &Location) -> Result<()> {
        self.update(
            id,
            "dir = ?2, worker_dir = ?3, repo = ?4, branch = ?5, base_ref = ?6",
            params![
                id,
                location.dir,
                location.worker_dir,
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

    /// Records the worker's terminal and the backend instance it lives on.
    pub fn set_term(&self, id: i64, term: &str, instance: Option<&str>) -> Result<()> {
        self.update(
            id,
            "term = ?2, term_instance = ?3",
            params![id, term, instance, now_millis()],
        )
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

    /// Starts a new conversation: `session_id` replaces the old one, and the
    /// transcript is unknown until the new session's hooks report it.
    pub fn start_session(&self, id: i64, session_id: Option<&str>) -> Result<()> {
        self.update(
            id,
            "session_id = ?2, transcript_path = NULL",
            params![id, session_id, now_millis()],
        )
    }

    /// Marks a refresh of the worker as running. `false` if another refresh
    /// started after `stale_before` (Unix ms) and still holds the mark.
    pub fn claim_refresh(&self, id: i64, stale_before: i64) -> Result<bool> {
        let claimed = self.conn.execute(
            "UPDATE workers SET refreshing_since = ?2 WHERE id = ?1 \
             AND (refreshing_since IS NULL OR refreshing_since < ?3)",
            params![id, now_millis(), stale_before],
        )?;
        if claimed == 0 {
            self.require_worker(id)?;
        }
        Ok(claimed > 0)
    }

    /// Clears the mark [`Store::claim_refresh`] set.
    pub fn end_refresh(&self, id: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE workers SET refreshing_since = NULL WHERE id = ?1",
            [id],
        )?;
        Ok(())
    }

    /// The worker's events of `kind`, oldest first.
    pub fn events_of_kind(&self, worker_id: i64, kind: &str) -> Result<Vec<Event>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, worker_id, ts, source, kind, payload FROM events \
             WHERE worker_id = ?1 AND kind = ?2 ORDER BY ts, id",
        )?;
        let rows = stmt.query_map(params![worker_id, kind], event_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// `assignments` uses `?1` for the id and the last parameter for
    /// `updated_at`.
    fn update(&self, id: i64, assignments: &str, params: &[&dyn rusqlite::ToSql]) -> Result<()> {
        let last = params.len();
        let changed = self.conn.execute(
            &format!("UPDATE workers SET {assignments}, updated_at = ?{last} WHERE id = ?1"),
            params,
        )?;
        if changed == 0 {
            return Err(StoreError::WorkerNotFound(id.to_string()));
        }
        Ok(())
    }

    /// Records a PR for the worker; `true` if it was new.
    pub fn add_pr(&self, worker_id: i64, url: &str, repo: &str, number: i64) -> Result<bool> {
        let now = now_millis();
        let added = self.conn.execute(
            "INSERT OR IGNORE INTO prs (worker_id, url, repo, number, found_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
            params![worker_id, url, repo, number, now],
        )?;
        Ok(added > 0)
    }

    /// Stores what `gh` last said about the PR at `url`, for every worker that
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

    /// The worker's PRs, oldest first.
    pub fn prs(&self, worker_id: i64) -> Result<Vec<Pr>> {
        self.query_prs("WHERE worker_id = ?1", [worker_id])
    }

    /// Every worker's PRs, oldest first.
    pub fn all_prs(&self) -> Result<Vec<Pr>> {
        self.query_prs("", [])
    }

    fn query_prs(&self, filter: &str, params: impl rusqlite::Params) -> Result<Vec<Pr>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT worker_id, url, repo, number, title, state, checks, found_at FROM prs \
             {filter} ORDER BY found_at, id"
        ))?;
        let prs = stmt
            .query_map(params, |row| {
                Ok(Pr {
                    worker_id: row.get(0)?,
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

    /// Deletes the worker's row and history. Its children move up to its
    /// parent, or to the top level if it had none.
    pub fn delete_worker(&self, id: i64) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE workers SET parent_id = (SELECT parent_id FROM workers WHERE id = ?1) \
             WHERE parent_id = ?1",
            [id],
        )?;
        let changed = tx.execute("DELETE FROM workers WHERE id = ?1", [id])?;
        tx.commit()?;
        if changed == 0 {
            return Err(StoreError::WorkerNotFound(id.to_string()));
        }
        Ok(())
    }

    pub fn record_event(
        &self,
        worker_id: i64,
        source: &str,
        kind: &str,
        payload: Option<&str>,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO events (worker_id, ts, source, kind, payload) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![worker_id, now_millis(), source, kind, payload],
        )?;
        Ok(())
    }

    /// The most recent `limit` events for a worker, newest first.
    pub fn recent_events(&self, worker_id: i64, limit: usize) -> Result<Vec<Event>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, worker_id, ts, source, kind, payload FROM events \
             WHERE worker_id = ?1 ORDER BY ts DESC, id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![worker_id, limit as i64], event_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// SQLite's `data_version`: it changes whenever another connection (a
    /// hook, the CLI, another dashboard thread) commits, and never for this
    /// connection's own writes. Cheap enough to poll many times a second.
    pub fn data_version(&self) -> Result<i64> {
        Ok(self
            .conn
            .query_row("PRAGMA data_version", [], |row| row.get(0))?)
    }
}

fn event_from_row(row: &Row<'_>) -> rusqlite::Result<Event> {
    Ok(Event {
        id: row.get(0)?,
        worker_id: row.get(1)?,
        ts: row.get(2)?,
        source: row.get(3)?,
        kind: row.get(4)?,
        payload: row.get(5)?,
    })
}

fn worker_from_row(row: &Row<'_>) -> rusqlite::Result<Result<Worker>> {
    let status: String = row.get(12)?;
    let status = match status.parse::<Status>() {
        Ok(status) => status,
        Err(err) => return Ok(Err(StoreError::Corrupt(err))),
    };
    Ok(Ok(Worker {
        id: row.get(0)?,
        handle: row.get(1)?,
        title: row.get(2)?,
        project: row.get(3)?,
        agent: row.get(4)?,
        dir: row.get(5)?,
        worker_dir: row.get(6)?,
        repo: row.get(7)?,
        branch: row.get(8)?,
        base_ref: row.get(9)?,
        term: row.get(10)?,
        term_instance: row.get(11)?,
        status,
        exit_code: row.get(13)?,
        session_id: row.get(14)?,
        transcript_path: row.get(15)?,
        parent_id: row.get(16)?,
        created_at: row.get(17)?,
        updated_at: row.get(18)?,
        refreshing_since: row.get(19)?,
        session: row.get(20)?,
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

    fn new_worker(prefix: &str) -> NewWorker {
        NewWorker {
            handle: HandleSpec::Prefix(prefix.to_owned()),
            agent: "claude".to_owned(),
            ..Default::default()
        }
    }

    #[test]
    fn sessions_take_the_lowest_free_name_and_end_with_their_workers() {
        let store = Store::open_in_memory().unwrap();
        let in_session = |session: Option<&str>| NewWorker {
            session: session.map(str::to_owned),
            ..new_worker("w")
        };
        let a = store.insert_worker(&in_session(None)).unwrap();
        let b = store.insert_worker(&in_session(None)).unwrap();
        let c = store.insert_worker(&in_session(Some("0"))).unwrap();
        assert_eq!((a.session.as_str(), b.session.as_str()), ("0", "1"));
        assert_eq!(c.session, "0");
        store.set_status(c.id, Status::Exited, Some(0)).unwrap();

        let sessions = store.sessions().unwrap();
        let summary: Vec<_> = sessions
            .iter()
            .map(|s| (s.name.as_str(), s.workers, s.live))
            .collect();
        // Session 0 was active last (c's status change).
        assert_eq!(summary, [("0", 2, 1), ("1", 1, 1)]);

        // Session 0 ends with its last worker; its name is free again.
        store.delete_worker(a.id).unwrap();
        store.delete_worker(c.id).unwrap();
        assert_eq!(store.sessions().unwrap().len(), 1);
        let d = store.insert_worker(&in_session(None)).unwrap();
        assert_eq!(d.session, "0");
    }

    #[test]
    fn children_of_a_deleted_worker_move_up_to_its_parent() {
        let store = Store::open_in_memory().unwrap();
        let add = |parent_id| {
            store
                .insert_worker(&NewWorker {
                    parent_id,
                    ..new_worker("w")
                })
                .unwrap()
                .id
        };
        let top = add(None);
        let middle = add(Some(top));
        let lower = add(Some(middle));
        let leaves = [add(Some(lower)), add(Some(lower))];
        let parent = |id| store.get_worker(id).unwrap().unwrap().parent_id;

        store.delete_worker(middle).unwrap();
        assert_eq!(parent(lower), Some(top));
        assert_eq!(leaves.map(parent), [Some(lower); 2], "only children move");

        store.delete_worker(lower).unwrap();
        assert_eq!(leaves.map(parent), [Some(top); 2]);

        store.delete_worker(top).unwrap();
        assert_eq!(leaves.map(parent), [None; 2]);
    }

    #[test]
    fn assigns_ids_and_handles() {
        let store = Store::open_in_memory().unwrap();
        let a = store.insert_worker(&new_worker("survey-hnsw")).unwrap();
        let b = store.insert_worker(&new_worker("worker")).unwrap();
        assert_eq!((a.id, a.handle.as_str()), (1, "survey-hnsw-1"));
        assert_eq!((b.id, b.handle.as_str()), (2, "worker-2"));
        assert_eq!(a.status, Status::Starting);
        assert_eq!(a.name(), "survey-hnsw-1");

        let exact = NewWorker {
            handle: HandleSpec::Exact("mine".to_owned()),
            ..new_worker("")
        };
        assert_eq!(store.insert_worker(&exact).unwrap().handle, "mine");
        assert!(matches!(
            store.insert_worker(&exact),
            Err(StoreError::WorkerExists(handle)) if handle == "mine"
        ));
        // A failed insert releases the write lock.
        assert_eq!(store.insert_worker(&new_worker("x")).unwrap().handle, "x-4");
    }

    #[test]
    fn caps_count_live_workers_and_children() {
        let store = Store::open_in_memory().unwrap();
        let caps = Caps {
            max_running: 3,
            max_children: 1,
        };
        let capped = |parent_id| NewWorker {
            caps: Some(caps),
            parent_id,
            ..new_worker("t")
        };
        let root = store.insert_worker(&capped(None)).unwrap();
        store.insert_worker(&capped(Some(root.id))).unwrap();
        assert!(matches!(
            store.insert_worker(&capped(Some(root.id))),
            Err(StoreError::TooManyChildren {
                children: 1,
                max: 1,
                ..
            })
        ));
        store.insert_worker(&capped(None)).unwrap();
        assert!(matches!(
            store.insert_worker(&capped(None)),
            Err(StoreError::TooManyRunning { running: 3, max: 3 })
        ));
        // Finished workers don't count.
        store.set_status(root.id, Status::Exited, Some(0)).unwrap();
        store.insert_worker(&capped(None)).unwrap();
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
                        store.insert_worker(&NewWorker {
                            caps: Some(Caps {
                                max_running: MAX,
                                max_children: MAX,
                            }),
                            ..new_worker("t")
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
        assert_eq!(
            Store::open(&path).unwrap().list_workers().unwrap().len(),
            MAX
        );
    }

    #[test]
    fn refresh_claims_are_exclusive_until_ended_or_stale() {
        let store = Store::open_in_memory().unwrap();
        let id = store.insert_worker(&new_worker("a")).unwrap().id;
        assert!(store.claim_refresh(id, 0).unwrap());
        assert!(store.require_worker(id).unwrap().refreshing_since.is_some());
        assert!(!store.claim_refresh(id, 0).unwrap(), "already claimed");
        // A claim older than the stale cutoff (a refresher that died) is taken over.
        assert!(store.claim_refresh(id, now_millis() + 1).unwrap());
        store.end_refresh(id).unwrap();
        assert!(store.require_worker(id).unwrap().refreshing_since.is_none());
        assert!(store.claim_refresh(id, 0).unwrap());
        assert!(matches!(
            store.claim_refresh(999, 0),
            Err(StoreError::WorkerNotFound(_))
        ));
    }

    #[test]
    fn start_session_forgets_the_old_transcript() {
        let store = Store::open_in_memory().unwrap();
        let id = store.insert_worker(&new_worker("a")).unwrap().id;
        store
            .set_session(id, Some("old"), Some("/t/old.jsonl"))
            .unwrap();
        store.start_session(id, Some("new")).unwrap();
        let worker = store.require_worker(id).unwrap();
        assert_eq!(worker.session_id.as_deref(), Some("new"));
        assert_eq!(worker.transcript_path, None);
    }

    #[test]
    fn databases_for_another_schema_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("synto.db");
        Store::open(&path).unwrap();
        // Reopening a database this version made is fine.
        Store::open(&path).unwrap();
        rusqlite::Connection::open(&path)
            .unwrap()
            .pragma_update(None, "user_version", 6)
            .unwrap();
        let err = Store::open(&path).err().unwrap();
        assert!(matches!(err, StoreError::SchemaVersion { found: 6 }));
        assert!(err.to_string().contains("delete synto.db"), "{err}");
    }

    #[test]
    fn ids_are_never_reused() {
        let store = Store::open_in_memory().unwrap();
        store.insert_worker(&new_worker("a")).unwrap();
        let b = store.insert_worker(&new_worker("b")).unwrap();
        store.delete_worker(b.id).unwrap();
        assert_eq!(store.insert_worker(&new_worker("c")).unwrap().handle, "c-3");
    }

    #[test]
    fn find_by_id_or_handle() {
        let store = Store::open_in_memory().unwrap();
        let worker = store.insert_worker(&new_worker("survey")).unwrap();
        assert_eq!(store.find("1").unwrap().id, worker.id);
        assert_eq!(store.find("survey-1").unwrap().id, worker.id);
        assert!(matches!(
            store.find("nope"),
            Err(StoreError::WorkerNotFound(_))
        ));
        assert!(matches!(
            store.find("99"),
            Err(StoreError::WorkerNotFound(_))
        ));
    }

    #[test]
    fn updates_location_status_title_term_and_session() {
        let store = Store::open_in_memory().unwrap();
        let id = store.insert_worker(&new_worker("a")).unwrap().id;
        store
            .set_location(
                id,
                &Location {
                    dir: "/w".to_owned(),
                    worker_dir: "/t".to_owned(),
                    branch: Some("synto/a-1".to_owned()),
                    ..Default::default()
                },
            )
            .unwrap();
        store.set_title(id, Some("Survey")).unwrap();
        store.set_term(id, "@1 %1", Some("123:456")).unwrap();
        store.set_status(id, Status::Exited, Some(2)).unwrap();
        store.set_session(id, Some("sid"), None).unwrap();
        store.set_session(id, None, Some("/t.jsonl")).unwrap();

        let worker = store.require_worker(id).unwrap();
        assert_eq!(
            (worker.dir.as_str(), worker.worker_dir.as_str()),
            ("/w", "/t")
        );
        assert_eq!(worker.branch.as_deref(), Some("synto/a-1"));
        assert_eq!(worker.name(), "Survey");
        assert_eq!(worker.term.as_deref(), Some("@1 %1"));
        assert_eq!(worker.term_instance.as_deref(), Some("123:456"));
        assert_eq!((worker.status, worker.exit_code), (Status::Exited, Some(2)));
        assert_eq!(worker.session_id.as_deref(), Some("sid"));
        assert_eq!(worker.transcript_path.as_deref(), Some("/t.jsonl"));
        assert!(matches!(
            store.set_status(99, Status::Idle, None),
            Err(StoreError::WorkerNotFound(_))
        ));
    }

    #[test]
    fn events_are_newest_first_and_cascade() {
        let store = Store::open_in_memory().unwrap();
        let id = store.insert_worker(&new_worker("a")).unwrap().id;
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

        store.delete_worker(id).unwrap();
        assert!(store.recent_events(id, 10).unwrap().is_empty());
    }

    #[test]
    fn reopening_a_file_keeps_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("synto.db");
        Store::open(&path)
            .unwrap()
            .insert_worker(&new_worker("a"))
            .unwrap();
        let store = Store::open(&path).unwrap();
        assert!(store.get_by_handle("a-1").unwrap().is_some());
    }

    #[test]
    fn prs_are_recorded_once_updated_and_deleted_with_the_worker() {
        let store = Store::open_in_memory().unwrap();
        let new = |handle: &str| {
            store
                .insert_worker(&NewWorker {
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
        store.delete_worker(a).unwrap();
        assert!(store.prs(a).unwrap().is_empty());
        assert_eq!(store.all_prs().unwrap().len(), 1);
    }

    #[test]
    fn data_version_tracks_other_connections() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("synto.db");
        let watcher = Store::open(&path).unwrap();
        let writer = Store::open(&path).unwrap();
        let before = watcher.data_version().unwrap();
        writer
            .insert_worker(&NewWorker {
                handle: HandleSpec::Exact("w".to_owned()),
                agent: "claude".to_owned(),
                ..Default::default()
            })
            .unwrap();
        let after = watcher.data_version().unwrap();
        assert_ne!(before, after);
        watcher.set_title(1, Some("mine")).unwrap();
        assert_eq!(
            watcher.data_version().unwrap(),
            after,
            "own writes don't count"
        );
    }
}
