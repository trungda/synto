//! The dashboard's background loader. Everything the dashboard shows that
//! costs I/O (tmux, git, transcripts, SQLite, `gh`) is gathered on this thread
//! and sent to the UI as updates, so keys and drawing never wait on it.
//!
//! Work is driven by change rather than a fixed refresh: SQLite's
//! `data_version` (polled every [`TICK`]) reveals hook and CLI writes within
//! a tick, transcripts are re-read only when they grow, and an update is sent
//! only when its contents differ from the last one sent.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use synto_core::Synto;
use synto_core::claude::{Activity, SessionStats, Subagent, TranscriptReader};
use synto_core::pr::PrRef;
use synto_core::worktree::{self, Changes};
use synto_mux::{Mux, PaneRef};
use synto_store::{Event as WorkerEvent, Pr, Status, Worker};

use super::Repo;
use super::prs::{Job, PrWatcher};
use crate::trace::Trace;
use crate::view::status_text;

/// How often the database is checked for changes.
const TICK: Duration = Duration::from_millis(20);
/// How often tmux is asked which panes exist, to catch panes that went away
/// without a hook firing (a killed window, a dead server).
const RECONCILE: Duration = Duration::from_secs(1);
/// How often transcripts are checked for growth.
const STATS: Duration = Duration::from_millis(500);
/// How often the selected worker's screen is captured while the dashboard
/// is on screen.
const SCREEN: Duration = Duration::from_millis(250);
/// How often it is captured while the dashboard's window is hidden (the user
/// is in an agent's window): often enough to be current when they return.
const SCREEN_HIDDEN: Duration = Duration::from_secs(1);
/// How often the selected worker's repositories (and their branches) are
/// looked up again.
const REPOS: Duration = Duration::from_secs(5);
/// How often worktrees are considered for a `git status`.
const GIT: Duration = Duration::from_millis(500);
/// The selected worker's worktree is checked this often (with its changes
/// since the base commit).
const GIT_SELECTED: Duration = Duration::from_secs(2);
/// Other worktrees: once their agent did something (status or transcript
/// changed), at most this often...
const GIT_ACTIVE: Duration = Duration::from_secs(10);
/// ...and otherwise this often while the worker runs.
const GIT_IDLE: Duration = Duration::from_secs(60);
/// Longest one cycle spends running `git`.
const GIT_BUDGET: Duration = Duration::from_millis(50);
/// Longest one cycle spends reading transcripts; the rest waits for the next
/// cycle, so a cold start never holds up status updates for long.
const STATS_BUDGET: Duration = Duration::from_millis(30);
/// Lines of the selected worker's screen (with scrollback) captured.
const SCREEN_LINES: usize = 2000;

/// What the UI asks of the loader.
enum Request {
    /// The selected worker changed: load its detail now.
    Select(Option<i64>),
    /// Something changed (the user acted): reload everything now.
    Refresh,
    /// The dashboard's session changed (its first worker started, or its
    /// last one was removed).
    Session(Option<String>),
    /// Show this pane in the dashboard's tmux session. Only the loader links
    /// windows there, so two links of one window never race.
    Show(PaneRef),
}

/// What the loader sends the UI: each is sent only when it changed.
pub enum Update {
    Workers(Vec<Worker>),
    /// Token usage, context size, working directories and PRs per worker id,
    /// from Claude transcripts.
    Stats(HashMap<i64, SessionStats>),
    /// Recorded pull requests per worker id.
    Prs(HashMap<i64, Vec<Pr>>),
    /// Git state of each worker's worktree.
    Git(HashMap<i64, Changes>),
    Detail(Box<DetailData>),
    /// The keys that bring the user back to the dashboard (`Ctrl-a 1`).
    BackKeys(String),
    Error(String),
}

/// What the detail pane shows for the selected worker.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DetailData {
    pub id: i64,
    pub screen: Option<String>,
    pub activity: Activity,
    pub subagents: Vec<Subagent>,
    pub repos: Vec<Repo>,
    pub events: Vec<WorkerEvent>,
}

/// The UI's handle on the loader thread, which stops when this is dropped.
pub struct Loader {
    requests: Sender<Request>,
    updates: Receiver<Update>,
}

impl Loader {
    /// Starts loading with `synto`, a handle of its own (see
    /// [`Synto::reopen`]), for a dashboard on `session`.
    pub fn start(synto: Synto, session: Option<String>, dashboard: String) -> Self {
        let (requests, request_rx) = mpsc::channel();
        let (update_tx, updates) = mpsc::channel();
        thread::spawn(move || State::new(synto, session, dashboard, update_tx).run(&request_rx));
        Loader { requests, updates }
    }

    pub fn set_session(&self, session: Option<String>) {
        let _ = self.requests.send(Request::Session(session));
    }

    pub fn select(&self, id: Option<i64>) {
        let _ = self.requests.send(Request::Select(id));
    }

    pub fn refresh(&self) {
        let _ = self.requests.send(Request::Refresh);
    }

    /// Takes the dashboard's terminal to `pane` (enter, `s`, `synto jump`).
    pub fn show(&self, pane: PaneRef) {
        let _ = self.requests.send(Request::Show(pane));
    }

    /// The next pending update, without waiting.
    pub fn try_recv(&self) -> Option<Update> {
        self.updates.try_recv().ok()
    }
}

/// When each kind of work last ran.
#[derive(Default)]
struct Clock {
    reconciled: Option<Instant>,
    stats: Option<Instant>,
    git: Option<Instant>,
    screen: Option<Instant>,
    repos: Option<Instant>,
}

fn due(at: Option<Instant>, every: Duration) -> bool {
    at.is_none_or(|at| at.elapsed() >= every)
}

struct State {
    synto: Synto,
    updates: Sender<Update>,
    selected: Option<i64>,
    /// The selection changed since the detail was last loaded.
    selection_changed: bool,
    /// Reload everything on the next cycle.
    forced: bool,
    /// Transcripts are still being read (a cold start): read on next cycle.
    stats_pending: bool,
    version: Option<i64>,
    clock: Clock,
    transcripts: TranscriptReader,
    /// Transcripts found by session id, for workers whose hooks never
    /// reported one. Keyed by session, since a refresh gives the worker a new
    /// one.
    found_transcripts: HashMap<String, PathBuf>,
    /// Transcripts each worker was refreshed from. They change only with a
    /// database write, so the cache is dropped whenever one happens.
    earlier: HashMap<i64, Vec<PathBuf>>,
    /// Git repository containing each directory an agent worked in (`None`:
    /// not in a repository).
    repo_roots: HashMap<PathBuf, Option<PathBuf>>,
    /// Each worker's transcript PRs as last recorded.
    recorded_prs: HashMap<i64, Vec<PrRef>>,
    pr_watcher: PrWatcher,
    workers: Vec<Worker>,
    /// The dashboard's synto session, whose summary its status line shows.
    session: Option<String>,
    /// The tmux session the dashboard runs in.
    dashboard: String,
    /// The windows last linked into and out of `dashboard`.
    links: Option<(Vec<String>, Vec<String>)>,
    stats: HashMap<i64, SessionStats>,
    prs: HashMap<i64, Vec<Pr>>,
    git: HashMap<i64, Changes>,
    /// When each worktree was last checked, and its activity key then.
    git_checked: HashMap<i64, (Instant, (i64, u64))>,
    detail: DetailData,
    /// Directories the repos in `detail` were computed from.
    repos_from: Vec<PathBuf>,
    last_error: Option<String>,
    /// The dashboard's own pane (`$TMUX_PANE`), and whether its window was
    /// visible at the last reconcile.
    own_pane: Option<String>,
    visible: bool,
    /// The keys back to the dashboard, once tmux told us.
    back_keys: Option<String>,
    /// What synto's tmux status line was last set to (`None`: not managed).
    status_line: Option<String>,
    trace: Trace,
}

impl State {
    fn new(
        synto: Synto,
        session: Option<String>,
        dashboard: String,
        updates: Sender<Update>,
    ) -> Self {
        let trace = Trace::new(synto.home.root());
        let own_pane = std::env::var("TMUX_PANE")
            .ok()
            .filter(|_| synto.mux.inside_this_server());
        State {
            synto,
            updates,
            selected: None,
            selection_changed: true,
            forced: true,
            stats_pending: false,
            version: None,
            clock: Clock::default(),
            transcripts: TranscriptReader::default(),
            found_transcripts: HashMap::new(),
            earlier: HashMap::new(),
            repo_roots: HashMap::new(),
            recorded_prs: HashMap::new(),
            pr_watcher: PrWatcher::start(),
            workers: Vec::new(),
            session,
            dashboard,
            links: None,
            stats: HashMap::new(),
            prs: HashMap::new(),
            git: HashMap::new(),
            git_checked: HashMap::new(),
            detail: DetailData::default(),
            repos_from: Vec::new(),
            last_error: None,
            own_pane,
            visible: true,
            back_keys: None,
            status_line: None,
            trace,
        }
    }

    fn run(mut self, requests: &Receiver<Request>) {
        loop {
            match requests.recv_timeout(TICK) {
                Ok(request) => self.handle(request),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            while let Ok(request) = requests.try_recv() {
                self.handle(request);
            }
            if !self.cycle() {
                return;
            }
        }
    }

    fn handle(&mut self, request: Request) {
        match request {
            Request::Select(id) => {
                if id != self.selected {
                    self.selected = id;
                    self.selection_changed = true;
                }
            }
            Request::Refresh => self.forced = true,
            Request::Session(session) => {
                self.session = session;
                self.forced = true;
            }
            Request::Show(pane) => {
                if let Err(err) = self.synto.mux.show(&self.dashboard, &pane) {
                    self.last_error = None;
                    self.error(format!("jump: {err}"));
                }
            }
        }
    }

    /// Does whatever is due; `false` once the UI is gone.
    fn cycle(&mut self) -> bool {
        self.trace.begin();
        let forced = std::mem::take(&mut self.forced);
        let version = self.synto.store.data_version().ok();
        let db_changed = forced || version.is_none() || version != self.version;
        self.version = version;
        if db_changed {
            self.earlier.clear();
        }
        let reconcile = forced || due(self.clock.reconciled, RECONCILE);
        let mut sent = true;

        if reconcile || db_changed {
            if reconcile && self.back_keys.is_none() {
                sent &= self.setup_tmux();
            }
            if reconcile {
                // tmux may have changed under us (a window unlinked by hand).
                self.links = None;
                self.clock.reconciled = Some(Instant::now());
                match self.synto.reconcile_panes() {
                    Ok(_) => {
                        self.last_error = None;
                        // Outside tmux, assume visible.
                        self.visible = self
                            .own_pane
                            .as_ref()
                            .is_none_or(|own| self.synto.mux.pane_visible(own).unwrap_or(true));
                    }
                    Err(err) => sent &= self.error(format!("refresh: {err}")),
                }
            }
            match self.synto.store.list_workers() {
                Ok(workers) if workers != self.workers => {
                    self.workers = workers;
                    sent &= self.send(Update::Workers(self.workers.clone()));
                }
                Ok(_) => {}
                Err(err) => sent &= self.error(format!("refresh: {err}")),
            }
            self.update_links();
            self.update_status_line();
            self.trace.mark("workers");
        }

        // The detail before the stats: on a cold start, parsing every
        // transcript takes a while, and the selected worker's screen matters
        // more.
        let selection_changed = std::mem::take(&mut self.selection_changed);
        let screen_every = if self.visible { SCREEN } else { SCREEN_HIDDEN };
        if selection_changed || db_changed || due(self.clock.screen, screen_every) {
            sent &= self.load_detail(selection_changed, db_changed);
            self.trace.mark("detail");
        }

        let mut prs_changed = db_changed;
        if db_changed || self.stats_pending || due(self.clock.stats, STATS) {
            self.clock.stats = Some(Instant::now());
            let stats = self.load_stats();
            if stats != self.stats {
                self.stats = stats;
                sent &= self.send(Update::Stats(self.stats.clone()));
                prs_changed |= self.record_transcript_prs();
            }
            self.trace.mark("stats");
        }

        if selection_changed || due(self.clock.git, GIT) {
            self.clock.git = Some(Instant::now());
            if self.load_git(selection_changed) {
                sent &= self.send(Update::Git(self.git.clone()));
            }
            self.trace.mark("git");
        }

        prs_changed |= self.apply_pr_lookups();
        if prs_changed {
            let mut prs: HashMap<i64, Vec<Pr>> = HashMap::new();
            for pr in self.synto.store.all_prs().unwrap_or_default() {
                prs.entry(pr.worker_id).or_default().push(pr);
            }
            if prs != self.prs {
                self.prs = prs;
                sent &= self.send(Update::Prs(self.prs.clone()));
            }
            self.trace.mark("prs");
        }
        self.start_pr_lookup(prs_changed);
        self.trace.end("cycle");
        sent
    }

    /// Learns the keys back to the dashboard, and starts keeping the
    /// summary its tmux session shows in its status line current.
    fn setup_tmux(&mut self) -> bool {
        let Some(keys) = self
            .own_pane
            .as_ref()
            .and_then(|own| self.synto.mux.back_keys(own))
        else {
            return true;
        };
        self.back_keys = Some(keys.clone());
        if self.synto.config.tmux.status_line {
            // Never a real summary, so the first update always happens.
            self.status_line = Some("\0".to_owned());
        }
        self.send(Update::BackKeys(keys))
    }

    /// Links this session's live workers into the dashboard's tmux session,
    /// next to the dashboard, and other sessions' out (e.g. after `synto
    /// attach` of a session whose last worker then ended).
    fn update_links(&mut self) {
        let mut links = (Vec::new(), Vec::new());
        for worker in &self.workers {
            let Some(window) = worker
                .tmux_window
                .clone()
                .filter(|_| worker.status.is_live())
            else {
                continue;
            };
            if self.session.as_deref() == Some(worker.session.as_str()) {
                links.0.push(window);
            } else {
                links.1.push(window);
            }
        }
        if self.links.as_ref() == Some(&links) {
            return;
        }
        // Fails only if the dashboard's tmux session is gone, which ends
        // the dashboard anyway.
        let _ = self
            .synto
            .mux
            .link_windows(&self.dashboard, &links.0, &links.1);
        self.links = Some(links);
    }

    /// Sets the summary in the dashboard's tmux session when it changed.
    fn update_status_line(&mut self) {
        let Some(current) = &self.status_line else {
            return;
        };
        let statuses: Vec<Status> = self
            .workers
            .iter()
            .filter(|worker| self.session.as_deref() == Some(worker.session.as_str()))
            .map(|worker| worker.status)
            .collect();
        let text = status_text(&statuses);
        if *current != text && self.synto.mux.set_status(&self.dashboard, &text).is_ok() {
            self.status_line = Some(text);
        }
    }

    fn send(&self, update: Update) -> bool {
        self.updates.send(update).is_ok()
    }

    /// Reports an error once, not on every cycle it persists.
    fn error(&mut self, text: String) -> bool {
        if self.last_error.as_ref() == Some(&text) {
            return true;
        }
        self.last_error = Some(text.clone());
        self.send(Update::Error(text))
    }

    /// The worker's Claude transcript: as reported by its hooks, else looked
    /// up by session id.
    fn transcript(&mut self, worker: &Worker) -> Option<PathBuf> {
        if let Some(path) = &worker.transcript_path {
            return Some(PathBuf::from(path));
        }
        let session = worker.session_id.as_ref()?;
        if let Some(path) = self.found_transcripts.get(session) {
            return Some(path.clone());
        }
        let path = self.synto.transcript(worker)?;
        self.found_transcripts.insert(session.clone(), path.clone());
        Some(path)
    }

    /// Every worker's transcript stats, within [`STATS_BUDGET`]: workers it
    /// doesn't reach keep their previous stats, and `stats_pending` asks for
    /// another pass. The selected worker goes first.
    fn load_stats(&mut self) -> HashMap<i64, SessionStats> {
        let started = Instant::now();
        let mut workers = self.workers.clone();
        workers.sort_by_key(|worker| Some(worker.id) != self.selected);
        let mut pending = false;
        let stats = workers
            .iter()
            .filter_map(|worker| {
                if started.elapsed() >= STATS_BUDGET {
                    pending = true;
                    return self.stats.get(&worker.id).map(|s| (worker.id, s.clone()));
                }
                // Conversations the worker was refreshed from still count
                // towards its usage, PRs and repos.
                let synto = &self.synto;
                let earlier = self
                    .earlier
                    .entry(worker.id)
                    .or_insert_with(|| synto.earlier_transcripts(worker.id).unwrap_or_default())
                    .clone();
                let current = self.transcript(worker);
                if current.is_none() && earlier.is_empty() {
                    return None;
                }
                let mut stats = current
                    .map(|transcript| self.transcripts.session(&transcript))
                    .unwrap_or_default();
                for transcript in earlier.iter().rev() {
                    let before = self.transcripts.session(transcript);
                    stats.absorb_earlier(&before);
                }
                Some((worker.id, stats))
            })
            .collect();
        self.stats_pending = pending || self.transcripts.behind();
        stats
    }

    /// Runs `git status` in the worktrees that are due, within
    /// [`GIT_BUDGET`]; `true` if anything changed.
    fn load_git(&mut self, selection_changed: bool) -> bool {
        let started = Instant::now();
        let mut workers: Vec<Worker> = self
            .workers
            .iter()
            .filter(|worker| worker.repo.is_some())
            .cloned()
            .collect();
        workers.sort_by_key(|worker| Some(worker.id) != self.selected);
        let ids: Vec<i64> = workers.iter().map(|worker| worker.id).collect();
        let before = self.git.len();
        self.git.retain(|id, _| ids.contains(id));
        let mut changed = self.git.len() != before;
        for worker in workers {
            if started.elapsed() >= GIT_BUDGET {
                break;
            }
            let selected = Some(worker.id) == self.selected;
            let output = self
                .stats
                .get(&worker.id)
                .map_or(0, |stats| stats.usage.output);
            let key = (worker.updated_at, output);
            let due = match self.git_checked.get(&worker.id) {
                None => true,
                Some(_) if selected && selection_changed => true,
                Some((at, _)) if selected => at.elapsed() >= GIT_SELECTED,
                Some((at, last)) => {
                    (*last != key && at.elapsed() >= GIT_ACTIVE)
                        || (worker.status.is_live() && at.elapsed() >= GIT_IDLE)
                }
            };
            if !due {
                continue;
            }
            self.git_checked.insert(worker.id, (Instant::now(), key));
            let base = worker.base_ref.as_deref().filter(|_| selected);
            let changes = match worktree::changes(Path::new(&worker.dir), base) {
                Ok(mut changes) => {
                    if changes.since_base.is_none() {
                        // Only the selected worker's is computed; keep the
                        // last one seen.
                        changes.since_base =
                            self.git.get(&worker.id).and_then(|old| old.since_base);
                    }
                    changes
                }
                // A worktree removed by hand, say.
                Err(_) => {
                    changed |= self.git.remove(&worker.id).is_some();
                    continue;
                }
            };
            if self.git.get(&worker.id) != Some(&changes) {
                self.git.insert(worker.id, changes);
                changed = true;
            }
        }
        changed
    }

    /// Records transcript PRs for workers whose list changed since the last
    /// call; `true` if any was new to the database.
    fn record_transcript_prs(&mut self) -> bool {
        let mut added = false;
        for (worker_id, stats) in &self.stats {
            if stats.prs.is_empty() || self.recorded_prs.get(worker_id) == Some(&stats.prs) {
                continue;
            }
            match self.synto.record_prs(*worker_id, &stats.prs) {
                Ok(new) => {
                    added |= new;
                    self.recorded_prs.insert(*worker_id, stats.prs.clone());
                }
                Err(err) => {
                    let _ = self.updates.send(Update::Error(format!("prs: {err}")));
                }
            }
        }
        added
    }

    /// Applies a finished background `gh` lookup; `true` if there was one.
    fn apply_pr_lookups(&mut self) -> bool {
        let Some(found) = self.pr_watcher.poll() else {
            return false;
        };
        for found in found {
            let _ = self
                .synto
                .record_prs(found.worker_id, std::slice::from_ref(&found.pr));
            if let Some(state) = &found.state {
                let _ = self.synto.store.set_pr_state(
                    &found.pr.url,
                    Some(&state.title),
                    Some(&state.state),
                    state.checks.as_deref(),
                );
            }
        }
        true
    }

    /// Starts the next `gh` lookup when due: every minute, or right away
    /// when `urgent` (a new PR appeared).
    fn start_pr_lookup(&mut self, urgent: bool) {
        if !self.pr_watcher.due(urgent) {
            return;
        }
        let batch = self
            .workers
            .iter()
            .filter_map(|worker| {
                let pushes = self
                    .stats
                    .get(&worker.id)
                    .map(|stats| stats.pushes.clone())
                    .unwrap_or_default();
                let known: Vec<_> = self
                    .prs
                    .get(&worker.id)
                    .into_iter()
                    .flatten()
                    .map(|pr| {
                        let pr_ref = PrRef {
                            url: pr.url.clone(),
                            repo: pr.repo.clone(),
                            number: pr.number,
                        };
                        (pr_ref, pr.state.as_deref() != Some("MERGED"))
                    })
                    .collect();
                (!pushes.is_empty() || !known.is_empty()).then_some(Job {
                    worker_id: worker.id,
                    pushes,
                    known,
                })
            })
            .collect();
        self.pr_watcher.submit(batch);
    }

    /// Loads the selected worker's detail and sends it if it changed.
    fn load_detail(&mut self, selection_changed: bool, db_changed: bool) -> bool {
        let Some(worker) = self
            .selected
            .and_then(|id| self.workers.iter().find(|w| w.id == id))
            .cloned()
        else {
            self.detail = DetailData::default();
            return true;
        };
        let fresh = selection_changed || self.detail.id != worker.id;
        let mut detail = if fresh {
            DetailData {
                id: worker.id,
                ..Default::default()
            }
        } else {
            self.detail.clone()
        };
        self.clock.screen = Some(Instant::now());
        // Reconciling keeps the stored pane current, so a live worker's pane
        // is captured directly rather than listing tmux's panes again.
        detail.screen = worker
            .tmux_pane
            .as_deref()
            .filter(|_| worker.status.is_live())
            .and_then(|pane| self.synto.mux.capture(pane, SCREEN_LINES).ok());
        if let Some(transcript) = self.transcript(&worker) {
            detail.activity = self.transcripts.activity(&transcript);
            detail.subagents = self.transcripts.subagents(&transcript);
        } else {
            detail.activity = Activity::default();
            detail.subagents = Vec::new();
        }
        let dirs = self
            .stats
            .get(&worker.id)
            .map(|stats| stats.dirs.clone())
            .unwrap_or_default();
        if fresh || dirs != self.repos_from || due(self.clock.repos, REPOS) {
            self.clock.repos = Some(Instant::now());
            detail.repos = self.repos(&worker, &dirs);
            self.repos_from = dirs;
        }
        if fresh || db_changed {
            detail.events = self
                .synto
                .store
                .recent_events(worker.id, 8)
                .unwrap_or_default();
        }
        if fresh || detail != self.detail {
            self.detail = detail;
            return self.send(Update::Detail(Box::new(self.detail.clone())));
        }
        true
    }

    /// Git repositories the worker's agent worked in (`dirs`, least recent
    /// first), most recent first, with their checked-out branch. Directories
    /// outside any repository (e.g. Claude's memory dir) are skipped.
    fn repos(&mut self, worker: &Worker, dirs: &[PathBuf]) -> Vec<Repo> {
        let own = Path::new(&worker.dir);
        let mut repos: Vec<Repo> = Vec::new();
        for dir in dirs.iter().rev() {
            let root = self
                .repo_roots
                .entry(dir.clone())
                .or_insert_with(|| worktree::repo_root(dir).ok())
                .clone();
            let Some(root) = root else {
                continue;
            };
            if repos.iter().any(|repo| repo.root == root) {
                continue;
            }
            repos.push(Repo {
                branch: worktree::current_branch(&root).ok().flatten(),
                own: root == own,
                root,
            });
        }
        repos
    }
}
