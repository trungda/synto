/// The whole schema. synto has no migrations: when the schema changes, bump
/// [`SCHEMA_VERSION`], and databases made for another version are refused
/// (delete them and start over).
pub(crate) const SCHEMA: &str = r#"
CREATE TABLE workers (
    -- Internal identity; AUTOINCREMENT so ids (and handles) are never reused.
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    -- Stable, filesystem-safe name used for paths, branches and terminals.
    handle           TEXT NOT NULL UNIQUE,
    -- Editable display name.
    title            TEXT,
    -- The synto session (one dashboard's group of workers, like a tmux
    -- session) the worker belongs to: `0`, `1`, ... A session exists exactly
    -- while it has workers. Not the agent's conversation (`session_id`).
    session          TEXT NOT NULL,
    project          TEXT,
    agent            TEXT NOT NULL,
    dir              TEXT NOT NULL,
    worker_dir       TEXT NOT NULL,
    repo             TEXT,
    branch           TEXT,
    base_ref         TEXT,
    -- The terminal the agent runs in, as the terminal backend names it
    -- (opaque to everything else).
    term             TEXT,
    -- The backend instance the terminal belongs to: references restart with
    -- every instance (e.g. a tmux server), so after a reboot an old one can
    -- name an unrelated terminal.
    term_instance    TEXT,
    status           TEXT NOT NULL,
    exit_code        INTEGER,
    session_id       TEXT,
    transcript_path  TEXT,
    parent_id        INTEGER,
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL,
    -- When the running refresh started (Unix ms): the refresher sets it so
    -- two refreshes never run at once.
    refreshing_since INTEGER
);
CREATE INDEX workers_parent ON workers(parent_id);
CREATE INDEX workers_session ON workers(session);

CREATE TABLE events (
    id        INTEGER PRIMARY KEY,
    worker_id INTEGER NOT NULL REFERENCES workers(id) ON DELETE CASCADE,
    ts        INTEGER NOT NULL,
    source    TEXT NOT NULL,
    kind      TEXT NOT NULL,
    payload   TEXT
);
CREATE INDEX events_worker ON events(worker_id, ts);

-- Pull requests a worker's agent opened or pushed a branch for.
CREATE TABLE prs (
    id         INTEGER PRIMARY KEY,
    worker_id  INTEGER NOT NULL REFERENCES workers(id) ON DELETE CASCADE,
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
    UNIQUE (worker_id, url)
);
CREATE INDEX prs_worker ON prs(worker_id);
"#;

/// Recorded in `PRAGMA user_version`. Bump it whenever [`SCHEMA`] changes.
pub(crate) const SCHEMA_VERSION: i64 = 9;
