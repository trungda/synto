/// Ordered schema migrations; `PRAGMA user_version` records how many ran.
/// Never edit a migration that has shipped; append a new one.
pub(crate) const MIGRATIONS: &[&str] = &[V1, V2, V3, V4, V5, V6];

/// Initial schema: tasks keyed by a user-chosen text id.
const V1: &str = r#"
CREATE TABLE tasks (
    id              TEXT PRIMARY KEY,
    project         TEXT,
    title           TEXT,
    agent           TEXT NOT NULL,
    dir             TEXT NOT NULL,
    task_dir        TEXT NOT NULL,
    repo            TEXT,
    branch          TEXT,
    base_ref        TEXT,
    tmux_window     TEXT,
    tmux_pane       TEXT,
    status          TEXT NOT NULL,
    exit_code       INTEGER,
    session_id      TEXT,
    transcript_path TEXT,
    parent_id       TEXT,
    created_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL
);
CREATE INDEX tasks_parent ON tasks(parent_id);

CREATE TABLE events (
    id      INTEGER PRIMARY KEY,
    task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    ts      INTEGER NOT NULL,
    source  TEXT NOT NULL,
    kind    TEXT NOT NULL,
    payload TEXT
);
CREATE INDEX events_task ON events(task_id, ts);
"#;

/// Integer ids: the old text id becomes the task's `handle`, and events and
/// parents are re-pointed at the new ids.
const V2: &str = r#"
CREATE TABLE tasks_v2 (
    -- Internal identity; AUTOINCREMENT so ids (and handles) are never reused.
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    -- Stable, filesystem-safe name used for paths, branches and tmux windows.
    handle          TEXT NOT NULL UNIQUE,
    -- Editable display name.
    title           TEXT,
    project         TEXT,
    agent           TEXT NOT NULL,
    dir             TEXT NOT NULL,
    task_dir        TEXT NOT NULL,
    repo            TEXT,
    branch          TEXT,
    base_ref        TEXT,
    tmux_window     TEXT,
    tmux_pane       TEXT,
    status          TEXT NOT NULL,
    exit_code       INTEGER,
    session_id      TEXT,
    transcript_path TEXT,
    parent_id       INTEGER,
    created_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL
);
INSERT INTO tasks_v2 (handle, title, project, agent, dir, task_dir, repo, branch, base_ref,
                      tmux_window, tmux_pane, status, exit_code, session_id, transcript_path,
                      created_at, updated_at)
SELECT id, title, project, agent, dir, task_dir, repo, branch, base_ref,
       tmux_window, tmux_pane, status, exit_code, session_id, transcript_path,
       created_at, updated_at
FROM tasks ORDER BY created_at, id;
UPDATE tasks_v2 SET parent_id = (
    SELECT parent.id FROM tasks old JOIN tasks_v2 parent ON parent.handle = old.parent_id
    WHERE old.id = tasks_v2.handle
);

CREATE TABLE events_v2 (
    id      INTEGER PRIMARY KEY,
    task_id INTEGER NOT NULL REFERENCES tasks_v2(id) ON DELETE CASCADE,
    ts      INTEGER NOT NULL,
    source  TEXT NOT NULL,
    kind    TEXT NOT NULL,
    payload TEXT
);
INSERT INTO events_v2 (id, task_id, ts, source, kind, payload)
SELECT e.id, t.id, e.ts, e.source, e.kind, e.payload
FROM events e JOIN tasks_v2 t ON t.handle = e.task_id;

DROP TABLE events;
DROP TABLE tasks;
-- Renaming also rewrites events_v2's foreign key to point at `tasks`.
ALTER TABLE tasks_v2 RENAME TO tasks;
ALTER TABLE events_v2 RENAME TO events;
CREATE INDEX tasks_parent ON tasks(parent_id);
CREATE INDEX events_task ON events(task_id, ts);
"#;

/// The tmux server a task's pane belongs to: pane ids restart at `%0` with
/// every server, so after a reboot an old id can name an unrelated new pane.
const V3: &str = r#"
ALTER TABLE tasks ADD COLUMN tmux_server TEXT;
"#;

/// Pull requests a task's agent opened or pushed a branch for.
const V4: &str = r#"
CREATE TABLE prs (
    id         INTEGER PRIMARY KEY,
    task_id    INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    url        TEXT NOT NULL,
    -- `host/owner/name`, as `gh --repo` takes it.
    repo       TEXT NOT NULL,
    number     INTEGER NOT NULL,
    title      TEXT,
    -- `gh`'s state (OPEN, MERGED, CLOSED) and a checks summary, refreshed in
    -- the background; NULL until first fetched.
    state      TEXT,
    checks     TEXT,
    found_at   INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    UNIQUE (task_id, url)
);
CREATE INDEX prs_task ON prs(task_id);
"#;

/// Tasks became workers: long-lived agents the user manages, not tickets with
/// an end. Renaming the table also renames its `sqlite_sequence` row, so ids
/// keep counting up; foreign keys follow the renamed table.
const V5: &str = r#"
ALTER TABLE tasks RENAME TO workers;
ALTER TABLE workers RENAME COLUMN task_dir TO worker_dir;
ALTER TABLE events RENAME COLUMN task_id TO worker_id;
ALTER TABLE prs RENAME COLUMN task_id TO worker_id;
DROP INDEX tasks_parent;
DROP INDEX events_task;
DROP INDEX prs_task;
CREATE INDEX workers_parent ON workers(parent_id);
CREATE INDEX events_worker ON events(worker_id, ts);
CREATE INDEX prs_worker ON prs(worker_id);
"#;

/// When a refresh of the worker started (Unix ms), while one runs: the
/// refresher sets it so two refreshes never run at once.
const V6: &str = r#"
ALTER TABLE workers ADD COLUMN refreshing_since INTEGER;
"#;

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::*;
    use crate::Store;

    #[test]
    fn v1_databases_migrate_to_integer_ids() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("synto.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(V1).unwrap();
            conn.pragma_update(None, "user_version", 1).unwrap();
            conn.execute_batch(
                "INSERT INTO tasks (id, agent, dir, task_dir, status, created_at, updated_at)
                     VALUES ('root', 'claude', '/w', '/t', 'idle', 1, 1);
                 INSERT INTO tasks (id, agent, dir, task_dir, status, parent_id, created_at,
                                    updated_at)
                     VALUES ('root/kid', 'shell', '/w2', '/t2', 'running', 'root', 2, 2);
                 INSERT INTO events (task_id, ts, source, kind) VALUES ('root/kid', 5, 'hook', 'stop');",
            )
            .unwrap();
        }

        let store = Store::open(&path).unwrap();
        let root = store.find("root").unwrap();
        let kid = store.find("root/kid").unwrap();
        assert_eq!((root.id, kid.id), (1, 2));
        assert_eq!(kid.parent_id, Some(1));
        assert_eq!(store.recent_events(kid.id, 10).unwrap()[0].kind, "stop");
        // New workers continue after the migrated ids (the V5 table rename
        // keeps the sequence), and cascades still work.
        let next = store
            .insert_worker(&crate::NewWorker {
                agent: "claude".to_owned(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(next.handle, "worker-3");
        store.delete_worker(kid.id).unwrap();
        assert!(store.recent_events(kid.id, 10).unwrap().is_empty());
    }
}
