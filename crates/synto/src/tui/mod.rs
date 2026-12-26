//! The dashboard: worker tree, live detail pane, and key bindings that map onto
//! the same operations as the CLI.

mod input;
mod prs;
mod ui;

use std::cell::Cell;
use std::collections::HashMap;
use std::io::stdout;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind,
};
use ratatui::crossterm::execute;
use synto_core::claude::{self, Activity, SessionStats, Subagent, TranscriptReader, Usage};
use synto_core::config::AgentKind;
use synto_core::ops::{DASHBOARD_WINDOW, Opened, RemoveOptions, dashboard_command};
use synto_core::{NewWorkerRequest, Synto, worktree};
use synto_mux::{Mux, PaneRef};
use synto_store::{Event as WorkerEvent, Pr, Worker};

use self::input::Input;
use self::prs::{Job, PrWatcher};
use crate::view::tree;

const REFRESH: Duration = Duration::from_secs(1);
/// How often the detail pane re-checks the repositories an agent worked in.
const REPOS_REFRESH: Duration = Duration::from_secs(5);
const SCREEN_LINES: usize = 2000;
/// Lines one wheel notch scrolls the screen pane.
const WHEEL_LINES: usize = 3;

/// `synto` with no arguments: open (or create) synto's tmux session with the
/// dashboard as its `dash` window. Inside tmux on the same server this
/// switches the current client there rather than starting a second dashboard
/// in the current pane.
pub fn launch(synto: &Synto) -> anyhow::Result<()> {
    // Remember where the user started synto, so the new-worker form can offer
    // that repository even when the dashboard window already existed.
    if let Ok(cwd) = std::env::current_dir() {
        let _ = std::fs::write(synto.home.launch_dir(), cwd.to_string_lossy().as_bytes());
    }
    let exe = std::env::current_exe()?.canonicalize()?;
    let command = dashboard_command(&exe, synto.home.root());
    let dash = synto.mux.ensure_window(DASHBOARD_WINDOW, &command)?;
    if synto.mux.switch_to(&dash)? {
        return Ok(());
    }
    // Outside tmux, or inside a different tmux server: attach this terminal.
    // TMUX is cleared because tmux refuses to attach from inside a session.
    let status = synto.mux.attach_command().env_remove("TMUX").status()?;
    if !status.success() {
        anyhow::bail!("tmux attach failed ({status})");
    }
    Ok(())
}

/// Runs the dashboard in the current terminal.
pub fn run(synto: &Synto) -> anyhow::Result<()> {
    let mut terminal = ratatui::init();
    let _ = execute!(stdout(), EnableBracketedPaste, EnableMouseCapture);
    let result = event_loop(synto, &mut terminal);
    let _ = execute!(stdout(), DisableBracketedPaste, DisableMouseCapture);
    ratatui::restore();
    result
}

fn event_loop(synto: &Synto, terminal: &mut DefaultTerminal) -> anyhow::Result<()> {
    let mut app = App::new(synto);
    app.refresh();
    loop {
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        if event::poll(Duration::from_millis(200))? {
            // Handle everything already queued before drawing again, so fast
            // typing and pastes never wait on a redraw per key.
            loop {
                if handle_event(synto, terminal, &mut app, event::read()?)? {
                    return Ok(());
                }
                if !event::poll(Duration::ZERO)? {
                    break;
                }
            }
            if app.dirty {
                app.refresh();
            }
        }
        // Refreshing runs tmux and git and reads transcripts on this thread;
        // skip it while the user is typing so keys never wait on it.
        if app.last_refresh.elapsed() >= REFRESH && !app.typing() {
            app.refresh();
        }
    }
}

/// Applies one terminal event; `true` means quit.
fn handle_event(
    synto: &Synto,
    terminal: &mut DefaultTerminal,
    app: &mut App<'_>,
    event: Event,
) -> anyhow::Result<bool> {
    let action = match event {
        Event::Key(key) if key.kind == KeyEventKind::Press => app.on_key(key),
        Event::Paste(text) => {
            app.on_paste(&text);
            Action::None
        }
        Event::Mouse(mouse) => {
            app.on_mouse(mouse);
            Action::None
        }
        _ => Action::None,
    };
    match action {
        Action::None => {}
        Action::Quit => return Ok(true),
        Action::Attach(pane) => {
            if !synto.mux.switch_to(&pane)? {
                // Not inside tmux: hand the terminal to tmux until the user
                // detaches, then come back to the dashboard.
                let _ = execute!(stdout(), DisableBracketedPaste, DisableMouseCapture);
                ratatui::restore();
                let status = synto.mux.attach_command().status();
                *terminal = ratatui::init();
                let _ = execute!(stdout(), EnableBracketedPaste, EnableMouseCapture);
                if let Err(err) = status {
                    app.error(format!("tmux attach: {err}"));
                }
            }
        }
    }
    Ok(false)
}

pub enum Action {
    None,
    Quit,
    Attach(PaneRef),
}

pub enum Mode {
    Normal,
    Send(Input),
    Rename(Input),
    New(NewForm),
    Confirm(Confirm),
    Diff {
        title: String,
        text: String,
        scroll: u16,
    },
    Help,
}

pub enum Confirm {
    Stop(String),
    Remove(String),
}

/// Only the prompt matters; agent and repo come pre-filled.
pub struct NewForm {
    pub fields: [Input; 3],
    pub focus: usize,
}

impl NewForm {
    pub const PROMPT: usize = 0;
    pub const AGENT: usize = 1;
    pub const REPO: usize = 2;
    pub const LABELS: [&'static str; 3] = ["prompt", "agent", "repo"];
    pub const HINTS: [&'static str; 3] = [
        "what the agent should do; its first line names the worker (paste works)",
        "from ~/.synto/config.toml",
        "git repo to give the worker its own worktree; blank = scratch dir",
    ];
}

/// A git repository an agent worked in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repo {
    pub root: PathBuf,
    pub branch: Option<String>,
    /// The worker's own directory (the worktree synto created for it).
    pub own: bool,
}

/// What the detail pane shows for the selected worker.
#[derive(Default)]
pub struct Detail {
    pub id: i64,
    pub screen: Option<String>,
    pub screen_changed: Option<Instant>,
    /// Lines scrolled up from the bottom of the screen pane; 0 follows the
    /// live screen.
    pub scroll: usize,
    /// The screen as it was when scrolling started, so the text stays put
    /// while the agent keeps printing.
    pub frozen: Option<String>,
    /// Inner height of the screen pane at the last draw, for paging.
    pub screen_height: Cell<usize>,
    pub activity: Activity,
    pub subagents: Vec<Subagent>,
    pub repos: Vec<Repo>,
    repos_at: Option<Instant>,
    pub events: Vec<WorkerEvent>,
}

pub struct App<'a> {
    pub synto: &'a Synto,
    pub workers: Vec<Worker>,
    /// Visible rows in tree order: (depth, index into `workers`).
    pub rows: Vec<(usize, usize)>,
    pub selected: usize,
    pub hide_finished: bool,
    pub detail: Detail,
    pub mode: Mode,
    pub message: Option<(String, bool)>,
    /// Token usage and working directories per worker id, from Claude
    /// transcripts.
    pub stats: HashMap<i64, SessionStats>,
    transcripts: TranscriptReader,
    /// Git repository containing each directory an agent worked in (`None`:
    /// not in a repository).
    repo_roots: HashMap<PathBuf, Option<PathBuf>>,
    /// Recorded pull requests per worker id.
    pub prs: HashMap<i64, Vec<Pr>>,
    pr_watcher: PrWatcher,
    /// Transcripts found by session id, for workers whose hooks never reported
    /// one. Keyed by session, since a refresh gives the worker a new one.
    found_transcripts: HashMap<String, PathBuf>,
    last_refresh: Instant,
    dirty: bool,
}

impl<'a> App<'a> {
    fn new(synto: &'a Synto) -> Self {
        App {
            synto,
            workers: Vec::new(),
            rows: Vec::new(),
            selected: 0,
            hide_finished: false,
            detail: Detail::default(),
            mode: Mode::Normal,
            message: None,
            stats: HashMap::new(),
            transcripts: TranscriptReader::default(),
            repo_roots: HashMap::new(),
            prs: HashMap::new(),
            pr_watcher: PrWatcher::start(),
            found_transcripts: HashMap::new(),
            last_refresh: Instant::now(),
            dirty: false,
        }
    }

    /// Whether a text box (new worker, message, rename) has the keyboard.
    fn typing(&self) -> bool {
        matches!(self.mode, Mode::New(_) | Mode::Send(_) | Mode::Rename(_))
    }

    pub fn selected_worker(&self) -> Option<&Worker> {
        self.rows.get(self.selected).map(|(_, i)| &self.workers[*i])
    }

    fn info(&mut self, text: impl Into<String>) {
        self.message = Some((text.into(), false));
    }

    fn error(&mut self, text: impl Into<String>) {
        self.message = Some((text.into(), true));
    }

    fn refresh(&mut self) {
        self.last_refresh = Instant::now();
        self.dirty = false;
        let selected_id = self.selected_worker().map(|t| t.id);
        match self.synto.workers() {
            Ok(workers) => self.workers = workers,
            Err(err) => self.error(format!("refresh: {err}")),
        }
        self.refresh_stats();
        self.refresh_prs();
        let index: HashMap<i64, usize> = self
            .workers
            .iter()
            .enumerate()
            .map(|(i, t)| (t.id, i))
            .collect();
        self.rows = tree(&self.workers)
            .into_iter()
            .filter(|(_, t)| !self.hide_finished || t.status.is_live())
            .map(|(depth, t)| (depth, index[&t.id]))
            .collect();
        if let Some(id) = selected_id
            && let Some(pos) = self
                .rows
                .iter()
                .position(|(_, i)| self.workers[*i].id == id)
        {
            self.selected = pos;
        }
        self.selected = self.selected.min(self.rows.len().saturating_sub(1));
        self.refresh_detail();
    }

    /// The worker's Claude transcript: as reported by its hooks, else looked up
    /// by session id.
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

    fn refresh_stats(&mut self) {
        let workers = self.workers.clone();
        self.stats = workers
            .iter()
            .filter_map(|worker| {
                // Conversations the worker was refreshed from still count
                // towards its usage, PRs and repos.
                let earlier = self
                    .synto
                    .earlier_transcripts(worker.id)
                    .unwrap_or_default();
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
    }

    /// Records PRs found in transcripts, applies finished background lookups,
    /// reloads the PR list and starts the next lookup when due.
    fn refresh_prs(&mut self) {
        let mut urgent = false;
        for (worker_id, stats) in &self.stats {
            match self.synto.record_prs(*worker_id, &stats.prs) {
                Ok(added) => urgent |= added,
                Err(err) => {
                    self.message = Some((format!("prs: {err}"), true));
                    return;
                }
            }
        }
        if let Some(found) = self.pr_watcher.poll() {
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
        }
        self.prs.clear();
        for pr in self.synto.store.all_prs().unwrap_or_default() {
            self.prs.entry(pr.worker_id).or_default().push(pr);
        }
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
                        let pr_ref = synto_core::pr::PrRef {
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

    /// Usage summed over every worker, finished ones included.
    pub fn total_usage(&self) -> Usage {
        let mut total = Usage::default();
        for stats in self.stats.values() {
            total += stats.usage;
        }
        total
    }

    /// Git repositories the worker's agent worked in, most recent first, with
    /// their checked-out branch. Directories outside any repository (e.g.
    /// Claude's memory dir) are skipped.
    fn repos(&mut self, worker: &Worker) -> Vec<Repo> {
        let dirs = self
            .stats
            .get(&worker.id)
            .map(|stats| stats.dirs.clone())
            .unwrap_or_default();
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

    /// Where `o` opens the editor: the repository the agent worked in most
    /// recently, else the worker's own directory.
    fn editor_dir(&self, worker: &Worker) -> PathBuf {
        self.detail
            .repos
            .first()
            .map(|repo| repo.root.clone())
            .unwrap_or_else(|| PathBuf::from(&worker.dir))
    }

    fn refresh_detail(&mut self) {
        let Some(worker) = self.selected_worker().cloned() else {
            self.detail = Detail::default();
            return;
        };
        if self.detail.id != worker.id {
            self.detail = Detail {
                id: worker.id,
                ..Default::default()
            };
        }
        // `refresh` just reconciled, so a live worker's pane is known to exist;
        // capturing it directly saves listing tmux's panes again.
        let screen = worker
            .tmux_pane
            .as_deref()
            .filter(|_| worker.status.is_live())
            .and_then(|pane| self.synto.mux.capture(pane, SCREEN_LINES).ok());
        if screen != self.detail.screen {
            self.detail.screen_changed = Some(Instant::now());
            self.detail.screen = screen;
        }
        let transcript = self.transcript(&worker);
        let transcript = transcript.as_deref();
        self.detail.activity = transcript.map(claude::read_activity).unwrap_or_default();
        self.detail.subagents = transcript.map(claude::subagents).unwrap_or_default();
        // A few git calls per repository: on selection, then every few seconds.
        if self
            .detail
            .repos_at
            .is_none_or(|at| at.elapsed() >= REPOS_REFRESH)
        {
            self.detail.repos = self.repos(&worker);
            self.detail.repos_at = Some(Instant::now());
        }
        self.detail.events = self
            .synto
            .store
            .recent_events(worker.id, 8)
            .unwrap_or_default();
    }

    fn on_mouse(&mut self, mouse: MouseEvent) {
        if !matches!(self.mode, Mode::Normal) {
            return;
        }
        match mouse.kind {
            MouseEventKind::ScrollUp => self.scroll_screen(WHEEL_LINES as isize),
            MouseEventKind::ScrollDown => self.scroll_screen(-(WHEEL_LINES as isize)),
            _ => {}
        }
    }

    /// Scrolls the screen pane `delta` lines up (negative: down), freezing
    /// the text while scrolled and following the live screen again at the
    /// bottom.
    fn scroll_screen(&mut self, delta: isize) {
        let detail = &mut self.detail;
        let Some(screen) = detail.frozen.as_ref().or(detail.screen.as_ref()) else {
            return;
        };
        let max = screen
            .lines()
            .count()
            .saturating_sub(detail.screen_height.get());
        detail.scroll = detail.scroll.saturating_add_signed(delta).min(max);
        if detail.scroll == 0 {
            detail.frozen = None;
        } else if detail.frozen.is_none() {
            detail.frozen = detail.screen.clone();
        }
    }

    fn on_paste(&mut self, text: &str) {
        match &mut self.mode {
            Mode::Send(input) | Mode::Rename(input) => input.paste(text),
            Mode::New(form) => form.fields[form.focus].paste(text),
            _ => {}
        }
    }

    fn on_key(&mut self, key: KeyEvent) -> Action {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return Action::Quit;
        }
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::Normal => self.on_normal_key(key),
            Mode::Send(input) => {
                self.on_send_key(key, input);
                Action::None
            }
            Mode::Rename(input) => {
                self.on_rename_key(key, input);
                Action::None
            }
            Mode::New(form) => {
                self.on_new_key(key, form);
                Action::None
            }
            Mode::Confirm(confirm) => {
                self.on_confirm_key(key, confirm);
                Action::None
            }
            Mode::Diff {
                title,
                text,
                scroll,
            } => {
                let lines = text.lines().count() as u16;
                let scroll = match key.code {
                    KeyCode::Char('q') | KeyCode::Esc => return Action::None,
                    KeyCode::Char('j') | KeyCode::Down => scroll.saturating_add(1),
                    KeyCode::Char('k') | KeyCode::Up => scroll.saturating_sub(1),
                    KeyCode::PageDown | KeyCode::Char(' ') => scroll.saturating_add(20),
                    KeyCode::PageUp => scroll.saturating_sub(20),
                    KeyCode::Char('g') => 0,
                    KeyCode::Char('G') => lines.saturating_sub(10),
                    _ => scroll,
                };
                self.mode = Mode::Diff {
                    title,
                    text,
                    scroll: scroll.min(lines),
                };
                Action::None
            }
            Mode::Help => Action::None,
        }
    }

    fn screen_page(&self) -> usize {
        self.detail.screen_height.get().max(2) - 1
    }

    fn on_normal_key(&mut self, key: KeyEvent) -> Action {
        self.message = None;
        let worker = self.selected_worker().cloned();
        match key.code {
            KeyCode::Char('q') => return Action::Quit,
            KeyCode::Char('j') | KeyCode::Down => {
                self.selected = (self.selected + 1).min(self.rows.len().saturating_sub(1));
                self.refresh_detail();
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.selected = self.selected.saturating_sub(1);
                self.refresh_detail();
            }
            KeyCode::Char('g') | KeyCode::Home => {
                self.selected = 0;
                self.refresh_detail();
            }
            KeyCode::Char('G') | KeyCode::End => {
                self.selected = self.rows.len().saturating_sub(1);
                self.refresh_detail();
            }
            KeyCode::PageUp => self.scroll_screen(self.screen_page() as isize),
            KeyCode::PageDown => self.scroll_screen(-(self.screen_page() as isize)),
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.scroll_screen(self.screen_page() as isize / 2)
            }
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.scroll_screen(-(self.screen_page() as isize / 2))
            }
            KeyCode::Char('R') => {
                match self.synto.resume_lost() {
                    Ok(results) if results.is_empty() => self.info("no lost workers to resume"),
                    Ok(results) => {
                        let failed: Vec<String> = results
                            .iter()
                            .filter_map(|(handle, result)| {
                                result.as_ref().err().map(|err| format!("{handle}: {err}"))
                            })
                            .collect();
                        let resumed = results.len() - failed.len();
                        if failed.is_empty() {
                            self.info(format!("resumed {resumed} lost worker(s)"));
                        } else {
                            self.error(format!("resumed {resumed}; failed {}", failed.join("; ")));
                        }
                    }
                    Err(err) => self.error(format!("resume: {err}")),
                }
                self.dirty = true;
            }
            KeyCode::Char('?') => self.mode = Mode::Help,
            KeyCode::Char('a') => {
                self.hide_finished = !self.hide_finished;
                self.dirty = true;
            }
            KeyCode::Char('n') => {
                let mut fields: [Input; 3] = Default::default();
                fields[NewForm::AGENT] = Input::with(self.synto.config.default_agent.clone());
                if let Some(repo) = launch_repo(self.synto) {
                    fields[NewForm::REPO] = Input::with(repo.to_string_lossy());
                }
                self.mode = Mode::New(NewForm {
                    fields,
                    focus: NewForm::PROMPT,
                });
            }
            _ => {
                let Some(worker) = worker else {
                    return Action::None;
                };
                return self.on_worker_key(key, worker);
            }
        }
        Action::None
    }

    fn on_worker_key(&mut self, key: KeyEvent, worker: Worker) -> Action {
        match key.code {
            KeyCode::Enter => match self.synto.pane(&worker) {
                Ok(Some(pane)) => return Action::Attach(pane),
                Ok(None) => self.error(format!(
                    "`{}` has no pane; press r to resume",
                    worker.name()
                )),
                Err(err) => self.error(err.to_string()),
            },
            KeyCode::Char('o') => {
                let dir = self.editor_dir(&worker);
                match self.synto.open_editor(&worker, &dir) {
                    Ok(Opened::Window(pane)) => return Action::Attach(pane),
                    Ok(Opened::Background) => {
                        let (editor, _) = self.synto.config.editor.resolve();
                        self.info(format!("opened {} in {editor}", dir.display()));
                    }
                    Err(err) => self.error(format!("editor: {err}")),
                }
            }
            KeyCode::Char('m') => self.mode = Mode::Send(Input::default()),
            KeyCode::Char('e') => self.mode = Mode::Rename(Input::with(worker.name())),
            KeyCode::Char('x') => self.mode = Mode::Confirm(Confirm::Stop(worker.handle)),
            KeyCode::Char('D') => self.mode = Mode::Confirm(Confirm::Remove(worker.handle)),
            KeyCode::Char('r') if worker.status.is_live() => {
                let claude = self
                    .synto
                    .config
                    .agents
                    .get(&worker.agent)
                    .is_some_and(|agent| agent.kind == AgentKind::Claude);
                if worker.refreshing_since.is_some() {
                    self.info(format!("`{}` is already being refreshed", worker.name()));
                } else if !claude {
                    self.info(format!(
                        "`{}` is running; only Claude workers can be refreshed",
                        worker.name()
                    ));
                } else {
                    match self.synto.spawn_refresh(&worker) {
                        Ok(()) => self.info(format!(
                            "refreshing `{}`: it updates its notes after this turn, then restarts fresh",
                            worker.name()
                        )),
                        Err(err) => self.error(format!("refresh: {err}")),
                    }
                }
                self.dirty = true;
            }
            KeyCode::Char('r') => {
                match self.synto.resume(&worker.handle) {
                    Ok(resumed) if resumed.tmux_pane == worker.tmux_pane => {
                        self.info(format!("`{}` is already running", worker.name()))
                    }
                    Ok(_) => self.info(format!("resumed `{}`", worker.name())),
                    Err(err) => self.error(format!("resume: {err}")),
                }
                self.dirty = true;
            }
            KeyCode::Char('d') => match self.synto.diff(&worker.handle) {
                Ok(text) => {
                    self.mode = Mode::Diff {
                        title: format!("diff: {}", worker.name()),
                        text,
                        scroll: 0,
                    }
                }
                Err(err) => self.error(err.to_string()),
            },
            _ => {}
        }
        Action::None
    }

    fn on_send_key(&mut self, key: KeyEvent, mut input: Input) {
        match key.code {
            KeyCode::Esc => {}
            KeyCode::Enter => {
                let Some(worker) = self.selected_worker().cloned() else {
                    return;
                };
                if input.value.trim().is_empty() {
                    return;
                }
                match self.synto.send(&worker.handle, &input.value) {
                    Ok(()) => self.info(format!("sent to `{}`", worker.name())),
                    Err(err) => self.error(format!("send: {err}")),
                }
                self.dirty = true;
            }
            _ => {
                input.edit(key);
                self.mode = Mode::Send(input);
            }
        }
    }

    fn on_rename_key(&mut self, key: KeyEvent, mut input: Input) {
        match key.code {
            KeyCode::Esc => {}
            KeyCode::Enter => {
                let Some(worker) = self.selected_worker().cloned() else {
                    return;
                };
                match self.synto.rename(&worker.handle, Some(&input.value)) {
                    Ok(worker) => self.info(format!("renamed to `{}`", worker.name())),
                    Err(err) => self.error(format!("rename: {err}")),
                }
                self.dirty = true;
            }
            _ => {
                input.edit(key);
                self.mode = Mode::Rename(input);
            }
        }
    }

    /// Enter starts the worker from any field; Tab moves between fields.
    fn on_new_key(&mut self, key: KeyEvent, mut form: NewForm) {
        let count = form.fields.len();
        match key.code {
            KeyCode::Esc => return,
            KeyCode::Tab | KeyCode::Down => form.focus = (form.focus + 1) % count,
            KeyCode::BackTab | KeyCode::Up => form.focus = (form.focus + count - 1) % count,
            KeyCode::Enter => {
                if let Err(err) = self.create(&form) {
                    self.error(format!("new: {err}"));
                    self.mode = Mode::New(form);
                }
                return;
            }
            _ => {
                form.fields[form.focus].edit(key);
            }
        }
        self.mode = Mode::New(form);
    }

    fn create(&mut self, form: &NewForm) -> anyhow::Result<()> {
        let prompt = &form.fields[NewForm::PROMPT].value;
        let agent = form.fields[NewForm::AGENT].value.trim();
        let repo = form.fields[NewForm::REPO].value.trim();
        let cwd = std::env::current_dir().unwrap_or_default();
        let worker = self.synto.new_worker(NewWorkerRequest {
            prompt: (!prompt.trim().is_empty()).then(|| prompt.clone()),
            agent: (!agent.is_empty()).then(|| agent.to_owned()),
            repo: (!repo.is_empty()).then(|| expand_path(repo, &cwd)),
            ..Default::default()
        })?;
        self.info(format!("started `{}` in {}", worker.name(), worker.dir));
        self.refresh();
        if let Some(pos) = self
            .rows
            .iter()
            .position(|(_, i)| self.workers[*i].id == worker.id)
        {
            self.selected = pos;
            self.refresh_detail();
        }
        Ok(())
    }

    fn on_confirm_key(&mut self, key: KeyEvent, confirm: Confirm) {
        let (yes, force) = match key.code {
            KeyCode::Char('y') => (true, false),
            KeyCode::Char('F') if matches!(confirm, Confirm::Remove(_)) => (true, true),
            _ => (false, false),
        };
        if !yes {
            return;
        }
        let result = match &confirm {
            Confirm::Stop(handle) => self
                .synto
                .stop(handle)
                .map(|()| format!("stopped `{handle}`")),
            Confirm::Remove(handle) => self
                .synto
                .remove(
                    handle,
                    RemoveOptions {
                        force,
                        delete_branch: false,
                    },
                )
                .map(|()| format!("removed `{handle}` (branch kept)")),
        };
        match result {
            Ok(text) => self.info(text),
            Err(err) => self.error(err.to_string()),
        }
        self.dirty = true;
    }
}

/// The git repository synto was last launched from, if any.
fn launch_repo(synto: &Synto) -> Option<PathBuf> {
    let dir = std::fs::read_to_string(synto.home.launch_dir())
        .map(PathBuf::from)
        .or_else(|_| std::env::current_dir())
        .ok()?;
    synto_core::worktree::repo_root(&dir).ok()
}

fn expand_path(path: &str, cwd: &Path) -> PathBuf {
    let path = match path.strip_prefix("~/") {
        Some(rest) => std::env::var_os("HOME")
            .map(|home| PathBuf::from(home).join(rest))
            .unwrap_or_else(|| PathBuf::from(path)),
        None => PathBuf::from(path),
    };
    if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    }
}
