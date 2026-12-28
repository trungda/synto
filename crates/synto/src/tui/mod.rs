//! The dashboard: worker tree, live detail pane, and key bindings that map onto
//! the same operations as the CLI.

mod input;
mod loader;
mod prs;
mod select;
mod ui;

use std::cell::Cell;
use std::collections::HashMap;
use std::io::stdout;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::layout::Rect;
use synto_core::claude::{Activity, SessionStats, Subagent, Usage};
use synto_core::config::AgentKind;
use synto_core::ops::{Opened, RemoveOptions};
use synto_core::shell::quote;
use synto_core::worktree::Changes;
use synto_core::{NewWorkerRequest, SessionChoice, Synto};
use synto_mux::{Mux, TermRef};
use synto_store::{Event as WorkerEvent, Pr, SessionInfo, Worker};

use self::input::Input;
use self::loader::{DetailData, Loader, Update};
use self::select::{Pos, Selection};
use crate::trace::Trace;
use crate::view::tree;

/// Longest the UI waits for input before applying the loader's updates.
const POLL: Duration = Duration::from_millis(30);
/// Redraw at least this often, so ages stay current.
const REDRAW: Duration = Duration::from_secs(1);
/// Lines one wheel notch scrolls the screen pane.
const WHEEL_LINES: usize = 3;

/// Opens a dashboard on `session` (`synto attach`) or, with `None`, on a new
/// session that exists once its first worker starts (`synto`), and takes
/// this terminal there, showing worker `jump` if given. The backend decides
/// what a dashboard is (for tmux, a session of its own with the dashboard in
/// its first window).
pub fn launch(synto: &Synto, session: Option<String>, jump: Option<&str>) -> anyhow::Result<()> {
    let exe = std::env::current_exe()?.canonicalize()?;
    let dir = std::env::current_dir()?;
    let command = |name: &str| {
        let mut line = format!(
            "SYNTO_HOME={} {} dashboard --id {}",
            quote(&synto.home.root().to_string_lossy()),
            quote(&exe.to_string_lossy()),
            quote(name)
        );
        if let Some(session) = &session {
            line.push_str(&format!(" --session {}", quote(session)));
        }
        if let Some(worker) = jump {
            line.push_str(&format!(" --jump {}", quote(worker)));
        }
        line
    };
    let mux = &synto.mux;
    let name = mux.new_dashboard(&dir, &command, synto.config.status_line)?;
    let attach = match mux.enter_dashboard(&name) {
        Ok(attach) => attach,
        Err(err) => {
            let _ = mux.close_dashboard(&name);
            return Err(err.into());
        }
    };
    if let Some(mut attach) = attach {
        let status = attach.status()?;
        if !status.success() {
            let _ = mux.close_dashboard(&name);
            anyhow::bail!("opening the dashboard failed ({status})");
        }
    }
    Ok(())
}

/// `synto dashboard`: runs the dashboard in the current terminal, which is
/// dashboard `dashboard` the backend started ([`launch`]), then shows
/// worker `jump` if given.
pub fn run(
    synto: &Synto,
    session: Option<String>,
    dashboard: String,
    jump: Option<String>,
) -> anyhow::Result<()> {
    let mut terminal = ratatui::init();
    let _ = execute!(stdout(), EnableBracketedPaste, EnableMouseCapture);
    let result = event_loop(synto, session, dashboard, jump, &mut terminal);
    let _ = execute!(stdout(), DisableBracketedPaste, DisableMouseCapture);
    ratatui::restore();
    result
}

fn event_loop(
    synto: &Synto,
    session: Option<String>,
    dashboard: String,
    jump: Option<String>,
    terminal: &mut DefaultTerminal,
) -> anyhow::Result<()> {
    let mut startup = Trace::new(synto.home.root());
    startup.begin();
    let mut app = App::new(synto, session, dashboard)?;
    if let Some(key) = jump {
        app.jump(&key);
    }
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
                if handle_event(&mut app, event::read()?) {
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
fn handle_event(app: &mut App<'_>, event: Event) -> bool {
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
        Action::Quit => return true,
        Action::Attach(pane) => app.loader.show(pane),
    }
    false
}

pub enum Action {
    None,
    Quit,
    Attach(TermRef),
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
    /// The screen as it was when scrolling or selecting started, so the text
    /// stays put while the agent keeps printing.
    pub frozen: Option<String>,
    /// Text being selected with the mouse, until the button is released.
    pub selection: Option<Selection>,
    /// Inside of the screen pane at the last draw, for paging and the mouse.
    pub screen_area: Cell<Rect>,
    pub activity: Activity,
    pub subagents: Vec<Subagent>,
    pub repos: Vec<Repo>,
    pub events: Vec<WorkerEvent>,
}

impl Detail {
    /// The text in the screen pane: the live screen, or the frozen one.
    pub fn shown(&self) -> Option<&String> {
        self.frozen.as_ref().or(self.screen.as_ref())
    }

    /// The lines of a `total`-line screen that fit the pane.
    pub fn visible_lines(&self, total: usize) -> Range<usize> {
        let end = total.saturating_sub(self.scroll);
        end.saturating_sub(self.screen_area.get().height.into())..end
    }

    /// The screen text's position under a terminal cell; cells outside the
    /// text give the nearest one. `None` if there is no text.
    fn position(&self, column: u16, row: u16) -> Option<Pos> {
        let area = self.screen_area.get();
        let visible = self.visible_lines(self.shown()?.lines().count());
        let last = visible.end.checked_sub(1)?;
        let line = visible.start + usize::from(row.saturating_sub(area.y));
        if line > last {
            return Some((last, usize::MAX));
        }
        Some((line, column.saturating_sub(area.x).into()))
    }
}

pub struct App<'a> {
    pub synto: &'a Synto,
    /// The synto session shown; `None` until a new one's first worker starts.
    pub session: Option<String>,
    /// The session's workers.
    pub workers: Vec<Worker>,
    /// The other sessions, most recently active first.
    pub others: Vec<SessionInfo>,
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
    /// The keys back to the dashboard from a worker's terminal, as the
    /// backend reports them.
    pub back_keys: String,
    loader: Loader,
    /// The selection the loader was last told about.
    told_selection: Option<Option<i64>>,
    needs_draw: bool,
    trace: Trace,
}

impl<'a> App<'a> {
    fn new(synto: &'a Synto, session: Option<String>, dashboard: String) -> anyhow::Result<Self> {
        let loader = Loader::start(synto.reopen()?, session.clone(), dashboard);
        let mut app = App {
            synto,
            session,
            workers: Vec::new(),
            others: Vec::new(),
            rows: Vec::new(),
            selected: 0,
            hide_finished: false,
            detail: Detail::default(),
            mode: Mode::Normal,
            message: None,
            stats: HashMap::new(),
            prs: HashMap::new(),
            git: HashMap::new(),
            back_keys: "the dashboard's key".to_owned(),
            loader,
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

    /// Selects worker `key` and shows its window (`synto jump`).
    fn jump(&mut self, key: &str) {
        let pane = self.synto.worker(key).and_then(|worker| {
            self.select_id(worker.id);
            self.synto.term(&worker)
        });
        match pane {
            Ok(Some(pane)) => self.loader.show(pane),
            Ok(None) => self.error(format!("`{key}` has no open pane")),
            Err(err) => self.error(format!("jump: {err}")),
        }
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

    /// Takes every session's workers: keeps this session's, keeping the same
    /// worker selected, and summarizes the others.
    fn set_workers(&mut self, all: Vec<Worker>) {
        let selected_id = self.selected_worker().map(|t| t.id);
        let (mine, others): (Vec<Worker>, Vec<Worker>) = all
            .into_iter()
            .partition(|worker| self.session.as_deref() == Some(worker.session.as_str()));
        if mine.is_empty() && self.session.is_some() {
            // The session ended with its last worker; the next worker starts
            // a new one, so it can't join another dashboard's session that
            // reused the name.
            self.session = None;
            self.loader.set_session(None);
        }
        self.others = summarize_sessions(&others);
        self.workers = mine;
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
        for worker in &self.workers {
            if let Some(stats) = self.stats.get(&worker.id) {
                total += stats.usage;
            }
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
            self.end_selection();
            return;
        }
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.end_selection();
                let area = self.detail.screen_area.get();
                if area.contains((mouse.column, mouse.row).into())
                    && let Some(at) = self.detail.position(mouse.column, mouse.row)
                {
                    let detail = &mut self.detail;
                    detail.selection = Some(Selection::new(at));
                    if detail.frozen.is_none() {
                        detail.frozen = detail.screen.clone();
                    }
                }
            }
            MouseEventKind::Drag(MouseButton::Left) if self.detail.selection.is_some() => {
                // Past the top or bottom edge, scroll to reach more text.
                let area = self.detail.screen_area.get();
                if mouse.row < area.y {
                    self.scroll_screen(1);
                } else if mouse.row >= area.bottom() {
                    self.scroll_screen(-1);
                }
                let at = self.detail.position(mouse.column, mouse.row);
                if let (Some(selection), Some(at)) = (&mut self.detail.selection, at) {
                    selection.extend(at);
                }
            }
            MouseEventKind::Up(MouseButton::Left) => self.copy_selection(),
            MouseEventKind::ScrollUp => self.scroll_screen(WHEEL_LINES as isize),
            MouseEventKind::ScrollDown => self.scroll_screen(-(WHEEL_LINES as isize)),
            _ => {}
        }
    }

    /// Copies the selected text, if any, and drops the selection.
    fn copy_selection(&mut self) {
        let detail = &self.detail;
        let text = match (&detail.selection, &detail.frozen) {
            (Some(selection), Some(screen)) => selection.text(screen),
            _ => String::new(),
        };
        self.end_selection();
        if text.trim().is_empty() {
            return;
        }
        match self.synto.mux.copy(&text) {
            Ok(()) => match text.lines().count() {
                1 => self.info("copied 1 line"),
                n => self.info(format!("copied {n} lines")),
            },
            Err(err) => self.error(format!("copy: {err}")),
        }
    }

    /// Drops the selection; the pane follows the live screen again unless
    /// it is scrolled.
    fn end_selection(&mut self) {
        self.detail.selection = None;
        if self.detail.scroll == 0 {
            self.detail.frozen = None;
        }
    }

    /// Scrolls the screen pane `delta` lines up (negative: down), freezing
    /// the text while scrolled and following the live screen again at the
    /// bottom.
    fn scroll_screen(&mut self, delta: isize) {
        let detail = &mut self.detail;
        let Some(screen) = detail.shown() else {
            return;
        };
        let max = screen
            .lines()
            .count()
            .saturating_sub(usize::from(detail.screen_area.get().height));
        detail.scroll = detail.scroll.saturating_add_signed(delta).min(max);
        if detail.scroll == 0 && detail.selection.is_none() {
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
        usize::from(self.detail.screen_area.get().height).max(2) - 1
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
                let Some(session) = self.session.clone() else {
                    self.info("no lost workers to resume");
                    return Action::None;
                };
                match self.synto.resume_lost(Some(&session)) {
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
                if let Some(repo) = launch_repo() {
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
            KeyCode::Enter => match self.synto.term(&worker) {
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
                    Ok(Opened::Terminal(term)) => return Action::Attach(term),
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
                    Ok(resumed) if resumed.term == worker.term => {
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
            session: match &self.session {
                Some(session) => SessionChoice::Named(session.clone()),
                None => SessionChoice::New,
            },
            ..Default::default()
        })?;
        if self.session.is_none() {
            self.session = Some(worker.session.clone());
            self.loader.set_session(self.session.clone());
        }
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

/// The git repository this dashboard was started in, if any.
fn launch_repo() -> Option<PathBuf> {
    synto_core::worktree::repo_root(&std::env::current_dir().ok()?).ok()
}

/// Sessions of `workers`, most recently active first.
fn summarize_sessions(workers: &[Worker]) -> Vec<SessionInfo> {
    let mut sessions: Vec<SessionInfo> = Vec::new();
    for worker in workers {
        let info = match sessions.iter_mut().find(|s| s.name == worker.session) {
            Some(info) => info,
            None => {
                sessions.push(SessionInfo {
                    name: worker.session.clone(),
                    workers: 0,
                    live: 0,
                    active_at: 0,
                });
                sessions.last_mut().expect("just pushed")
            }
        };
        info.workers += 1;
        info.live += usize::from(worker.status.is_live());
        info.active_at = info.active_at.max(worker.updated_at);
    }
    sessions.sort_by_key(|session| std::cmp::Reverse(session.active_at));
    sessions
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
