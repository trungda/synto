//! The dashboard: worker tree, live detail pane, and key bindings that map onto
//! the same operations as the CLI.

mod input;
mod loader;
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
use synto_core::claude::{Activity, SessionStats, Subagent, Usage};
use synto_core::config::AgentKind;
use synto_core::ops::{DASHBOARD_WINDOW, Opened, RemoveOptions, dashboard_command};
use synto_core::worktree::Changes;
use synto_core::{NewWorkerRequest, Synto};
use synto_mux::{Mux, PaneRef};
use synto_store::{Event as WorkerEvent, Pr, Worker};

use self::input::Input;
use self::loader::{DetailData, Loader, Update};
use crate::trace::Trace;
use crate::view::tree;

/// Longest the UI waits for input before applying the loader's updates.
const POLL: Duration = Duration::from_millis(30);
/// Redraw at least this often, so ages stay current.
const REDRAW: Duration = Duration::from_secs(1);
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
    let mut startup = Trace::new(synto.home.root());
    startup.begin();
    let mut app = App::new(synto)?;
    startup.mark("open");
    terminal.draw(|frame| ui::draw(frame, &mut app))?;
    startup.mark("first-frame");
    startup.end("startup");
    app.needs_draw = false;
    let mut drawn = Some(Instant::now());
    loop {
        // Ages ("3s ago") tick even when nothing else changes.
        if app.needs_draw || drawn.is_none_or(|at| at.elapsed() >= REDRAW) {
            app.trace.begin();
            terminal.draw(|frame| ui::draw(frame, &mut app))?;
            app.trace.mark("draw");
            app.trace.end("draw");
            app.needs_draw = false;
            drawn = Some(Instant::now());
        }
        if event::poll(POLL)? {
            // Handle everything already queued before drawing again, so fast
            // typing and pastes never wait on a redraw per key.
            loop {
                if handle_event(synto, terminal, &mut app, event::read()?)? {
                    return Ok(());
                }
                app.needs_draw = true;
                if !event::poll(Duration::ZERO)? {
                    break;
                }
            }
        }
        while let Some(update) = app.loader.try_recv() {
            app.apply(update);
        }
        app.sync_selection();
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
    /// The loader has sent this worker's detail (until then the screen is
    /// unknown rather than missing).
    pub loaded: bool,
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
    /// Recorded pull requests per worker id.
    pub prs: HashMap<i64, Vec<Pr>>,
    /// Git state of each worker's worktree.
    pub git: HashMap<i64, Changes>,
    /// The keys back to the dashboard from a worker's window, with the
    /// user's tmux prefix and window numbering.
    pub back_keys: String,
    loader: Loader,
    /// The selection the loader was last told about.
    told_selection: Option<Option<i64>>,
    needs_draw: bool,
    trace: Trace,
}

impl<'a> App<'a> {
    fn new(synto: &'a Synto) -> anyhow::Result<Self> {
        let mut app = App {
            synto,
            workers: Vec::new(),
            rows: Vec::new(),
            selected: 0,
            hide_finished: false,
            detail: Detail::default(),
            mode: Mode::Normal,
            message: None,
            stats: HashMap::new(),
            prs: HashMap::new(),
            git: HashMap::new(),
            back_keys: "your tmux prefix, then the dashboard's window number".to_owned(),
            loader: Loader::start(synto.reopen()?),
            told_selection: None,
            needs_draw: true,
            trace: Trace::new(synto.home.root()),
        };
        // The stored rows are enough for the first frame; the loader fills in
        // the rest (pane checks, transcripts, screens) right after.
        app.reload();
        app.sync_selection();
        Ok(app)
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

    /// After the user acted: re-reads the workers from the database right
    /// away (cheap), and has the loader re-check everything else.
    fn reload(&mut self) {
        match self.synto.store.list_workers() {
            Ok(workers) => self.set_workers(workers),
            Err(err) => self.error(format!("refresh: {err}")),
        }
        self.loader.refresh();
    }

    fn apply(&mut self, update: Update) {
        self.needs_draw = true;
        match update {
            Update::Workers(workers) => self.set_workers(workers),
            Update::Stats(stats) => self.stats = stats,
            Update::Prs(prs) => self.prs = prs,
            Update::Git(git) => self.git = git,
            Update::BackKeys(keys) => self.back_keys = keys,
            Update::Detail(data) => self.set_detail(*data),
            Update::Error(text) => self.error(text),
        }
    }

    /// Replaces the worker list, keeping the same worker selected.
    fn set_workers(&mut self, workers: Vec<Worker>) {
        let selected_id = self.selected_worker().map(|t| t.id);
        self.workers = workers;
        self.rebuild_rows();
        if let Some(id) = selected_id {
            self.select_id(id);
        }
    }

    fn rebuild_rows(&mut self) {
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
        self.selected = self.selected.min(self.rows.len().saturating_sub(1));
    }

    fn select_id(&mut self, id: i64) {
        if let Some(pos) = self
            .rows
            .iter()
            .position(|(_, i)| self.workers[*i].id == id)
        {
            self.selected = pos;
        }
    }

    /// Tells the loader when the selection changed, and clears the previous
    /// worker's detail.
    fn sync_selection(&mut self) {
        let id = self.selected_worker().map(|t| t.id);
        if self.told_selection == Some(id) {
            return;
        }
        self.told_selection = Some(id);
        self.loader.select(id);
        if self.detail.id != id.unwrap_or_default() {
            self.detail = Detail {
                id: id.unwrap_or_default(),
                ..Default::default()
            };
            self.needs_draw = true;
        }
    }

    fn set_detail(&mut self, data: DetailData) {
        if self.selected_worker().map(|t| t.id) != Some(data.id) {
            // For a worker no longer selected.
            return;
        }
        if self.detail.id != data.id {
            self.detail = Detail {
                id: data.id,
                ..Default::default()
            };
        }
        let detail = &mut self.detail;
        detail.loaded = true;
        if data.screen != detail.screen {
            detail.screen_changed = Some(Instant::now());
            detail.screen = data.screen;
        }
        detail.activity = data.activity;
        detail.subagents = data.subagents;
        detail.repos = data.repos;
        detail.events = data.events;
    }

    /// Usage summed over every worker, finished ones included.
    pub fn total_usage(&self) -> Usage {
        let mut total = Usage::default();
        for stats in self.stats.values() {
            total += stats.usage;
        }
        total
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
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.selected = self.selected.saturating_sub(1);
            }
            KeyCode::Char('g') | KeyCode::Home => {
                self.selected = 0;
            }
            KeyCode::Char('G') | KeyCode::End => {
                self.selected = self.rows.len().saturating_sub(1);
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
                self.reload();
            }
            KeyCode::Char('?') => self.mode = Mode::Help,
            KeyCode::Char('a') => {
                self.hide_finished = !self.hide_finished;
                self.rebuild_rows();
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
            KeyCode::Char('s') => {
                let dir = self.editor_dir(&worker);
                match self.synto.open_shell(&worker, &dir) {
                    Ok(pane) => return Action::Attach(pane),
                    Err(err) => self.error(format!("shell: {err}")),
                }
            }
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
                self.reload();
            }
            KeyCode::Char('r') => {
                match self.synto.resume(&worker.handle) {
                    Ok(resumed) if resumed.tmux_pane == worker.tmux_pane => {
                        self.info(format!("`{}` is already running", worker.name()))
                    }
                    Ok(_) => self.info(format!("resumed `{}`", worker.name())),
                    Err(err) => self.error(format!("resume: {err}")),
                }
                self.reload();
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
                self.reload();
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
                self.reload();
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
        self.reload();
        self.select_id(worker.id);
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
        self.reload();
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
