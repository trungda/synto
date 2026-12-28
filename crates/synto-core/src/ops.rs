//! Worker operations shared by the CLI and the TUI.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use synto_mux::{Mux, SpawnSpec, TermInfo, TermRef, Tmux};
use synto_store::{
    Caps, HandleSpec, Location, NewWorker, SessionInfo, Status, Store, Worker, now_millis,
};

use crate::agent::{LaunchContext, LaunchMode, agent_command, pane_command, reports_status};
use crate::config::{AgentConfig, AgentKind, Config};
use crate::error::IoContext;
use crate::paths::{Home, notes_file, outputs_dir};
use crate::pr::PrRef;
use crate::shell::quote;
use crate::{Error, Result, claude, worktree};

/// Environment variable holding the numeric id of the worker an agent process
/// belongs to.
pub const WORKER_ENV: &str = "SYNTO_WORKER";

/// The worker this process runs in, from [`WORKER_ENV`].
pub fn worker_from_env() -> Option<String> {
    std::env::var(WORKER_ENV).ok()
}

const PROMPT_FILE: &str = "prompt.md";
const SYSTEM_PROMPT_FILE: &str = "system-prompt.md";
/// First prompt of the fresh conversation a refresh starts.
const REFRESH_PROMPT_FILE: &str = "refresh-prompt.md";

/// A refresh mark older than this belongs to a refresher that died; another
/// refresh may take over.
const REFRESH_STALE_MS: i64 = 60 * 60 * 1000;
/// Longest a refresh waits for the worker to finish its turn, and then for
/// the checkpoint turn.
const TURN_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// After a failed refresh, auto-refresh holds off this long before retrying.
const AUTO_RETRY_MS: i64 = 30 * 60 * 1000;
#[cfg(not(test))]
const POLL: Duration = Duration::from_secs(1);
#[cfg(test)]
const POLL: Duration = Duration::from_millis(10);
const CLAUDE_SETTINGS_FILE: &str = "claude-settings.json";
/// Project-local Claude settings, relative to the agent's directory.
const CLAUDE_LOCAL_SETTINGS_FILE: &str = ".claude/settings.local.json";

/// Where [`Synto::open_editor`] opened the editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Opened {
    /// A terminal editor, in a terminal of its own.
    Terminal(TermRef),
    /// A GUI editor, launched in the background.
    Background,
}

/// Everything is optional: a worker can be started from just a prompt.
#[derive(Debug, Clone, Default)]
pub struct NewWorkerRequest {
    pub prompt: Option<String>,
    /// Display name; defaults to the prompt's first line.
    pub title: Option<String>,
    /// Exact handle; defaults to a slug of the title plus the id
    /// (`survey-hnsw-12`).
    pub handle: Option<String>,
    /// Agent name from the config; `None` uses `default_agent`.
    pub agent: Option<String>,
    /// Repository to create a worktree from; `None` runs in a scratch dir.
    pub repo: Option<PathBuf>,
    /// Worktree branch; defaults to `synto/<handle>`.
    pub branch: Option<String>,
    /// Commit the worktree branch starts from; defaults to the repo's `HEAD`.
    pub base: Option<String>,
    pub project: Option<String>,
    /// Parent worker, by id or handle.
    pub parent: Option<String>,
    /// The synto session to add the worker to.
    pub session: SessionChoice,
}

/// Which synto session a new worker joins.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SessionChoice {
    /// The parent's session; without a parent, the most recently active
    /// session, or a new one if there is none.
    #[default]
    Auto,
    /// A new session (a dashboard's first worker).
    New,
    /// This session, created if it doesn't exist yet.
    Named(String),
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RefreshOptions {
    /// Restart right away, without asking the worker to update its notes.
    pub now: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RemoveOptions {
    /// Remove even if the agent is running or the worktree is dirty.
    pub force: bool,
    /// Also delete the worker's git branch.
    pub delete_branch: bool,
}

pub struct Synto<M: Mux = Tmux> {
    pub home: Home,
    pub config: Config,
    pub store: Store,
    pub mux: M,
    /// Claude Code's config directory, where transcripts live.
    pub claude_dir: Option<PathBuf>,
    exe: PathBuf,
}

/// The terminal backend `config.backend` names, checked to be usable. The
/// only place synto names a backend: everything else is generic over [`Mux`].
fn backend(config: &Config) -> Result<Tmux> {
    match config.backend.as_str() {
        "tmux" => {
            Tmux::check_installed()?;
            Ok(
                Tmux::new(config.tmux.socket.clone(), config.tmux.session.clone())
                    .with_back_key(Some(config.back_key.clone())),
            )
        }
        other => Err(Error::Invalid(format!(
            "unknown backend `{other}` in config.toml (available: tmux)"
        ))),
    }
}

impl Synto<Tmux> {
    /// Opens synto's home (creating it and a default config on first use).
    pub fn open() -> Result<Self> {
        let home = Home::discover()?;
        std::fs::create_dir_all(home.root())
            .context(|| format!("create {}", home.root().display()))?;
        let config = Config::load_or_init(&home.config())?;
        let store = Store::open(&home.db())?;
        let exe = std::env::current_exe()
            .and_then(|exe| exe.canonicalize())
            .context(|| "locate the synto binary".to_owned())?;
        let mux = backend(&config)?;
        Ok(Synto::with_parts(home, config, store, mux, exe))
    }
}

impl<M: Mux + Clone> Synto<M> {
    /// Another handle on the same home with its own database connection, for
    /// a background thread.
    pub fn reopen(&self) -> Result<Self> {
        let store = Store::open(&self.home.db())?;
        Ok(Synto::with_parts(
            self.home.clone(),
            self.config.clone(),
            store,
            self.mux.clone(),
            self.exe.clone(),
        ))
    }
}

impl<M: Mux> Synto<M> {
    pub fn with_parts(home: Home, config: Config, store: Store, mux: M, exe: PathBuf) -> Self {
        Synto {
            home,
            config,
            store,
            mux,
            claude_dir: claude::config_dir(),
            exe,
        }
    }

    /// The worker's Claude transcript: as reported by its hooks, else looked up
    /// by session id.
    pub fn transcript(&self, worker: &Worker) -> Option<PathBuf> {
        if let Some(path) = &worker.transcript_path {
            return Some(PathBuf::from(path));
        }
        claude::find_transcript(self.claude_dir.as_deref()?, worker.session_id.as_deref()?)
    }

    pub fn new_worker(&self, req: NewWorkerRequest) -> Result<Worker> {
        if let Some(handle) = &req.handle {
            validate_handle(handle)?;
        }
        if let SessionChoice::Named(name) = &req.session {
            validate_session(name)?;
        }
        let agent_name = req
            .agent
            .clone()
            .unwrap_or_else(|| self.config.default_agent.clone());
        let agent = self.config.agent(&agent_name)?.clone();
        let parent = match &req.parent {
            Some(parent) => Some(self.store.find(parent)?),
            None => None,
        };
        self.check_depth(parent.as_ref())?;
        let repo = match &req.repo {
            Some(path) => Some(Repo {
                checkout: worktree::repo_root(path)?,
                main: worktree::main_root(path)?,
            }),
            None => None,
        };

        let title = req
            .title
            .clone()
            .or_else(|| req.prompt.as_deref().and_then(default_title));
        let handle = match &req.handle {
            Some(handle) => HandleSpec::Exact(handle.clone()),
            None => HandleSpec::Prefix(slugify(title.as_deref().unwrap_or_default())),
        };
        let project = req
            .project
            .clone()
            .or_else(|| parent.as_ref().and_then(|p| p.project.clone()))
            .or_else(|| repo.as_ref().map(|repo| dir_name(&repo.main)));
        let session_id = (agent.kind == AgentKind::Claude && agent.session_id)
            .then(|| uuid::Uuid::new_v4().to_string());
        // Children always join their parent's session, so a delegating
        // worker's children show up in the dashboard it runs in.
        let session = match (&parent, &req.session) {
            (Some(parent), _) => Some(parent.session.clone()),
            (None, SessionChoice::Named(name)) => Some(name.clone()),
            (None, SessionChoice::New) => None,
            (None, SessionChoice::Auto) => self
                .store
                .sessions()?
                .into_iter()
                .next()
                .map(|session| session.name),
        };
        let worker = self.store.insert_worker(&NewWorker {
            handle,
            title,
            project,
            agent: agent_name,
            session_id,
            parent_id: parent.map(|p| p.id),
            session,
            caps: Some(Caps {
                max_running: self.config.limits.max_running,
                max_children: self.config.limits.max_children,
            }),
        })?;

        let mut created = Created::default();
        let result = self.create(&worker, &req, repo.as_ref(), &agent, &mut created);
        if result.is_err() {
            created.undo();
            let _ = self.store.delete_worker(worker.id);
        }
        result
    }

    fn create(
        &self,
        worker: &Worker,
        req: &NewWorkerRequest,
        repo: Option<&Repo>,
        agent: &AgentConfig,
        created: &mut Created,
    ) -> Result<Worker> {
        let worker_dir = self.home.worker_dir(&worker.handle);
        if worker_dir.exists() {
            return Err(Error::Invalid(format!(
                "{} already exists (left over from an earlier worker?)",
                worker_dir.display()
            )));
        }
        let outputs = outputs_dir(&worker_dir);
        create_dir(&outputs)?;
        created.worker_dir = Some(worker_dir.clone());

        let location = match repo {
            Some(Repo { checkout, main }) => {
                let base = worktree::resolve(checkout, req.base.as_deref().unwrap_or("HEAD"))?;
                let branch = req
                    .branch
                    .clone()
                    .unwrap_or_else(|| format!("synto/{}", worker.handle));
                let path = self.home.worktree(&dir_name(main), &worker.handle);
                if let Some(parent) = path.parent() {
                    create_dir(parent)?;
                }
                worktree::add(main, &path, &branch, &base)?;
                created.worktree = Some((main.clone(), path.clone(), branch.clone()));
                Location {
                    dir: path_string(&path),
                    worker_dir: path_string(&worker_dir),
                    repo: Some(path_string(main)),
                    branch: Some(branch),
                    base_ref: Some(base),
                }
            }
            None => {
                let work = worker_dir.join("work");
                create_dir(&work)?;
                Location {
                    dir: path_string(&work),
                    worker_dir: path_string(&worker_dir),
                    ..Default::default()
                }
            }
        };
        self.store.set_location(worker.id, &location)?;

        let prompt_file = match &req.prompt {
            Some(prompt) => Some(write_file(&worker_dir.join(PROMPT_FILE), prompt)?),
            None => None,
        };
        let system_prompt_file = write_file(
            &worker_dir.join(SYSTEM_PROMPT_FILE),
            &system_prompt(&worker.handle, &outputs, &notes_file(&worker_dir)),
        )?;
        let settings_file = match agent.kind {
            AgentKind::Claude => Some(self.write_claude_settings(
                worker.id,
                &worker_dir,
                Path::new(&location.dir),
                location.repo.is_some(),
            )?),
            AgentKind::Generic => None,
        };

        let ctx = LaunchContext {
            worker_id: &worker.handle,
            worker_dir: &worker_dir,
            outputs_dir: &outputs,
            prompt_file: prompt_file.as_deref(),
            system_prompt_file: Some(&system_prompt_file),
            settings_file: settings_file.as_deref(),
            session_id: worker.session_id.as_deref(),
            synto_exe: &self.exe,
        };
        self.launch(
            worker,
            agent,
            Path::new(&location.dir),
            &ctx,
            LaunchMode::Start,
        )?;
        self.store
            .record_event(worker.id, "synto", "created", None)?;
        Ok(self.store.require_worker(worker.id)?)
    }

    /// Writes Claude's hook settings to the worker dir (passed with `--settings`)
    /// and to the agent dir's `.claude/settings.local.json`. Wrappers such as
    /// declawd pass their own `--settings`, which replaces synto's; project
    /// settings are merged instead, so the hooks load either way (Claude
    /// dedupes identical hook commands). A local settings file synto didn't
    /// write is left alone.
    fn write_claude_settings(
        &self,
        worker_id: i64,
        worker_dir: &Path,
        dir: &Path,
        in_repo: bool,
    ) -> Result<PathBuf> {
        let settings = serde_json::to_string_pretty(&claude::settings_json(
            &self.exe,
            self.home.root(),
            worker_id,
            &notes_file(worker_dir),
        ))
        .unwrap_or_default();
        let local = dir.join(CLAUDE_LOCAL_SETTINGS_FILE);
        let ours = match std::fs::read_to_string(&local) {
            Ok(text) => claude::is_synto_settings(&text),
            Err(_) => !local.exists(),
        };
        if ours {
            if in_repo {
                worktree::exclude(dir, &format!("/{CLAUDE_LOCAL_SETTINGS_FILE}"))?;
            }
            if let Some(parent) = local.parent() {
                create_dir(parent)?;
            }
            write_file(&local, &settings)?;
        }
        write_file(&worker_dir.join(CLAUDE_SETTINGS_FILE), &settings)
    }

    fn launch(
        &self,
        worker: &Worker,
        agent: &AgentConfig,
        dir: &Path,
        ctx: &LaunchContext<'_>,
        mode: LaunchMode,
    ) -> Result<TermRef> {
        let command = pane_command(&agent_command(agent, ctx, mode), ctx);
        let mut env = vec![
            (WORKER_ENV.to_owned(), worker.id.to_string()),
            ("SYNTO_HOME".to_owned(), path_string(self.home.root())),
            ("SYNTO_OUTPUTS".to_owned(), path_string(ctx.outputs_dir)),
            (
                "SYNTO_NOTES".to_owned(),
                path_string(&notes_file(ctx.worker_dir)),
            ),
        ];
        if let Ok(path) = std::env::var("PATH") {
            env.push(("PATH".to_owned(), path));
        }
        let term = self.mux.spawn(&SpawnSpec {
            name: &worker.handle,
            dir,
            command: &command,
            env: &env,
        })?;
        let instance = self.mux.instance()?;
        self.store
            .set_term(worker.id, term.as_str(), instance.as_deref())?;
        let status = if reports_status(agent) {
            Status::Starting
        } else {
            Status::Running
        };
        self.store.set_status(worker.id, status, None)?;
        Ok(term)
    }

    /// Fails if a child of `parent` would be nested deeper than
    /// `limits.max_depth`. The running and children caps are checked by the
    /// store, atomically with the insert (see [`NewWorker::caps`]).
    fn check_depth(&self, parent: Option<&Worker>) -> Result<()> {
        let Some(parent) = parent else {
            return Ok(());
        };
        let max_depth = self.config.limits.max_depth;
        let mut depth = 1;
        let mut cursor = parent.parent_id;
        while let Some(id) = cursor {
            depth += 1;
            cursor = self.store.get_worker(id)?.and_then(|t| t.parent_id);
        }
        if depth > max_depth {
            return Err(Error::Invalid(format!(
                "worker would be {depth} levels deep (limits.max_depth = {max_depth})"
            )));
        }
        Ok(())
    }

    /// Brings stored statuses in line with the terminals that actually exist.
    pub fn reconcile(&self) -> Result<()> {
        self.reconcile_terms().map(drop)
    }

    /// [`Synto::reconcile`], returning synto's terminals it saw.
    pub fn reconcile_terms(&self) -> Result<Vec<TermInfo>> {
        let live = self.live_terms()?;
        for worker in self.store.list_workers()? {
            if !worker.status.is_live() || worker.term.is_none() {
                continue;
            }
            match live.get(&worker) {
                Some(term) if !term.dead => self.status_from_transcript(&worker)?,
                None => {
                    self.store.set_status(worker.id, Status::Killed, None)?;
                    self.store
                        .record_event(worker.id, "synto", "term-gone", None)?;
                }
                Some(term) if term.dead => {
                    self.store.set_status(worker.id, Status::Exited, None)?;
                    self.store
                        .record_event(worker.id, "synto", "term-dead", None)?;
                }
                Some(_) => {}
            }
        }
        Ok(live.terms.into_values().collect())
    }

    /// Status fallback for Claude workers whose hooks never reported in (they
    /// set the transcript path on session start): idle or running, from the
    /// end of the transcript found by session id. Hooks stay authoritative
    /// whenever they work.
    fn status_from_transcript(&self, worker: &Worker) -> Result<()> {
        let claude = self
            .config
            .agents
            .get(&worker.agent)
            .is_some_and(|agent| agent.kind == AgentKind::Claude);
        if !claude || worker.transcript_path.is_some() {
            return Ok(());
        }
        let Some(working) = self
            .transcript(worker)
            .and_then(|transcript| claude::is_working(&transcript))
        else {
            return Ok(());
        };
        let status = if working {
            Status::Running
        } else {
            Status::Idle
        };
        if status != worker.status {
            self.store.set_status(worker.id, status, worker.exit_code)?;
            self.store
                .record_event(worker.id, "transcript", status.as_str(), None)?;
        }
        Ok(())
    }

    /// Reconciles, then returns all workers oldest first.
    pub fn workers(&self) -> Result<Vec<Worker>> {
        self.reconcile()?;
        Ok(self.store.list_workers()?)
    }

    /// Reconciles, then returns every session, most recently active first.
    pub fn sessions(&self) -> Result<Vec<SessionInfo>> {
        self.reconcile()?;
        Ok(self.store.sessions()?)
    }

    /// Looks a worker up by numeric id or handle.
    pub fn worker(&self, key: &str) -> Result<Worker> {
        Ok(self.store.find(key)?)
    }

    /// Sets (or with `None`, clears) the worker's display name.
    pub fn rename(&self, key: &str, title: Option<&str>) -> Result<Worker> {
        let worker = self.worker(key)?;
        let title = title.map(str::trim).filter(|t| !t.is_empty());
        self.store.set_title(worker.id, title)?;
        Ok(self.store.require_worker(worker.id)?)
    }

    /// The worker's terminal, if it still exists.
    pub fn term(&self, worker: &Worker) -> Result<Option<TermRef>> {
        let Some(term) = &worker.term else {
            return Ok(None);
        };
        let exists = self.live_terms()?.get(worker).is_some();
        Ok(exists.then(|| TermRef::new(term.clone())))
    }

    /// Resumes every worker whose terminal disappeared without the user
    /// stopping it (the terminal backend died, e.g. a crash or reboot), oldest
    /// first. Workers
    /// stopped with `stop` stay stopped. Each result is paired with the worker's
    /// handle so one failure doesn't hide the rest. `session` limits it to
    /// one synto session.
    pub fn resume_lost(&self, session: Option<&str>) -> Result<Vec<(String, Result<Worker>)>> {
        self.reconcile()?;
        let mut results = Vec::new();
        for worker in self.store.list_workers()? {
            if worker.status != Status::Killed
                || session.is_some_and(|session| session != worker.session)
            {
                continue;
            }
            let lost = self
                .store
                .recent_events(worker.id, 1)?
                .first()
                .is_some_and(|event| event.kind == "term-gone");
            if lost {
                results.push((worker.handle.clone(), self.resume(&worker.handle)));
            }
        }
        Ok(results)
    }

    fn require_term(&self, worker: &Worker) -> Result<TermRef> {
        self.term(worker)?.ok_or_else(|| {
            Error::Invalid(format!(
                "worker `{}` has no open terminal (try `synto resume {}`)",
                worker.handle, worker.handle
            ))
        })
    }

    pub fn capture(&self, worker: &Worker, lines: usize) -> Result<String> {
        let term = self.require_term(worker)?;
        Ok(self.mux.capture(&term, lines)?)
    }

    /// Opens `dir` (one of `worker`'s directories) in the configured editor: a
    /// terminal editor in a new terminal named `edit/<handle>`, a GUI editor in
    /// the background.
    pub fn open_editor(&self, worker: &Worker, dir: &Path) -> Result<Opened> {
        let (editor, terminal) = self.config.editor.resolve();
        let command = format!("{editor} {}", quote(&path_string(dir)));
        if terminal {
            let env: Vec<(String, String)> = std::env::var("PATH")
                .map(|path| ("PATH".to_owned(), path))
                .into_iter()
                .collect();
            let term = self.mux.spawn(&SpawnSpec {
                name: &format!("edit/{}", worker.handle),
                dir,
                command: &command,
                env: &env,
            })?;
            return Ok(Opened::Terminal(term));
        }
        // Backgrounded by the shell so a long-running GUI process is never
        // left for synto to reap.
        let status = Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("{command} >/dev/null 2>&1 &"))
            .current_dir(dir)
            .stdin(Stdio::null())
            .status()
            .context(|| format!("run `{editor}`"))?;
        if !status.success() {
            return Err(Error::Invalid(format!("`{editor}` failed ({status})")));
        }
        Ok(Opened::Background)
    }

    /// A shell in `dir` (one of `worker`'s directories), in a terminal named
    /// `sh/<handle>` next to the agent's: created on first use, the same one
    /// afterwards.
    pub fn open_shell(&self, worker: &Worker, dir: &Path) -> Result<TermRef> {
        let command = format!(
            "cd {} && exec \"${{SHELL:-/bin/sh}}\"",
            quote(&path_string(dir))
        );
        Ok(self
            .mux
            .ensure_term(&format!("sh/{}", worker.handle), &command)?)
    }

    /// Records PRs for a worker; `true` if any was new.
    pub fn record_prs(&self, worker_id: i64, prs: &[PrRef]) -> Result<bool> {
        let mut added = false;
        for pr in prs {
            added |= self.store.add_pr(worker_id, &pr.url, &pr.repo, pr.number)?;
        }
        Ok(added)
    }

    /// Records the PR at `url` for worker `key` (`synto pr add`).
    pub fn add_pr(&self, key: &str, url: &str) -> Result<(Worker, PrRef)> {
        let worker = self.worker(key)?;
        let pr = PrRef::parse(url).ok_or_else(|| {
            Error::Invalid(format!(
                "`{url}` is not a pull request URL (https://host/owner/repo/pull/N)"
            ))
        })?;
        self.record_prs(worker.id, std::slice::from_ref(&pr))?;
        Ok((worker, pr))
    }

    pub fn send(&self, key: &str, text: &str) -> Result<()> {
        let worker = self.worker(key)?;
        let term = self.require_term(&worker)?;
        self.mux.send_text(&term, text)?;
        self.store
            .record_event(worker.id, "user", "message", None)?;
        Ok(())
    }

    /// Kills the worker's terminal. The worker, its directory and worktree stay.
    pub fn stop(&self, key: &str) -> Result<()> {
        let worker = self.worker(key)?;
        if let Some(term) = self.term(&worker)? {
            self.mux.kill(&term)?;
        }
        if worker.status.is_live() {
            self.store
                .set_status(worker.id, Status::Killed, worker.exit_code)?;
        }
        self.store.record_event(worker.id, "user", "stop", None)?;
        Ok(())
    }

    /// Restarts the agent's conversation in a fresh terminal. A worker that is
    /// still running is returned unchanged.
    pub fn resume(&self, key: &str) -> Result<Worker> {
        let worker = self.worker(key)?;
        let term = self.term(&worker)?;
        if worker.status.is_live() && term.is_some() {
            return Ok(worker);
        }
        if let Some(term) = term {
            // The agent exited and only synto's fallback shell is left.
            self.mux.kill(&term)?;
        }
        let agent = self.config.agent(&worker.agent)?.clone();
        let worker_dir = PathBuf::from(&worker.worker_dir);
        let outputs = outputs_dir(&worker_dir);
        let settings = worker_dir.join(CLAUDE_SETTINGS_FILE);
        // Rewritten too, so a resumed worker gets synto's current
        // instructions.
        let system_prompt_file = write_file(
            &worker_dir.join(SYSTEM_PROMPT_FILE),
            &system_prompt(&worker.handle, &outputs, &notes_file(&worker_dir)),
        )?;
        if agent.kind == AgentKind::Claude {
            // Rewrite in case the synto binary moved since the worker started.
            self.write_claude_settings(
                worker.id,
                &worker_dir,
                Path::new(&worker.dir),
                worker.repo.is_some(),
            )?;
        }
        let ctx = LaunchContext {
            worker_id: &worker.handle,
            worker_dir: &worker_dir,
            outputs_dir: &outputs,
            prompt_file: None,
            system_prompt_file: Some(&system_prompt_file),
            settings_file: (agent.kind == AgentKind::Claude).then_some(settings.as_path()),
            session_id: worker.session_id.as_deref(),
            synto_exe: &self.exe,
        };
        self.launch(
            &worker,
            &agent,
            Path::new(&worker.dir),
            &ctx,
            LaunchMode::Resume,
        )?;
        self.store.record_event(worker.id, "user", "resume", None)?;
        Ok(self.store.require_worker(worker.id)?)
    }

    /// Continues a Claude worker in a fresh conversation primed with its notes,
    /// for when the old one has grown heavy. Unless `opts.now`, a live worker
    /// first finishes its turn, then is asked to update its notes, and is
    /// restarted once that turn ends. Blocks until done (up to
    /// 30 minutes per wait); the dashboard and auto-refresh run it in
    /// the background with [`spawn_refresh`].
    pub fn refresh(&self, key: &str, opts: RefreshOptions) -> Result<Worker> {
        let worker = self.worker(key)?;
        let agent = self.config.agent(&worker.agent)?.clone();
        if agent.kind != AgentKind::Claude {
            return Err(Error::Invalid(format!(
                "`{}` runs `{}`; only Claude workers can be refreshed",
                worker.handle, worker.agent
            )));
        }
        if !self
            .store
            .claim_refresh(worker.id, now_millis() - REFRESH_STALE_MS)?
        {
            return Err(Error::Invalid(format!(
                "`{}` is already being refreshed",
                worker.handle
            )));
        }
        let result = self.refresh_claimed(&worker, &agent, opts);
        let _ = self.store.end_refresh(worker.id);
        if let Err(err) = &result {
            let payload = serde_json::json!({ "error": err.to_string() }).to_string();
            let _ = self
                .store
                .record_event(worker.id, "synto", "refresh-failed", Some(&payload));
        }
        // Re-read: the row `refresh_claimed` returned still had the mark.
        result.and_then(|_| Ok(self.store.require_worker(worker.id)?))
    }

    fn refresh_claimed(
        &self,
        worker: &Worker,
        agent: &AgentConfig,
        opts: RefreshOptions,
    ) -> Result<Worker> {
        let live = worker.status.is_live() && self.term(worker)?.is_some();
        if live && !opts.now {
            self.wait_for(worker, "finish its turn", |w| w.status == Status::Idle)?;
            let notes = notes_file(Path::new(&worker.worker_dir));
            let sent_at = now_millis();
            self.send(&worker.handle, &checkpoint_message(&notes))?;
            self.store
                .record_event(worker.id, "synto", "checkpoint", None)?;
            self.wait_for(worker, "update its notes", |w| {
                self.turn_ended_since(w.id, sent_at)
            })?;
        }
        self.restart_fresh(worker, agent)
    }

    /// Polls (reconciling, so the transcript fallback applies) until `done`
    /// holds for the worker. Fails if the worker stops or [`TURN_TIMEOUT`]
    /// passes.
    fn wait_for(&self, worker: &Worker, what: &str, done: impl Fn(&Worker) -> bool) -> Result<()> {
        let deadline = Instant::now() + TURN_TIMEOUT;
        loop {
            self.reconcile()?;
            let current = self.store.require_worker(worker.id)?;
            if !current.status.is_live() {
                return Err(Error::Invalid(format!(
                    "`{}` stopped ({}) while waiting for it to {what}",
                    worker.handle, current.status
                )));
            }
            if done(&current) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(Error::Invalid(format!(
                    "timed out waiting for `{}` to {what}",
                    worker.handle
                )));
            }
            std::thread::sleep(POLL);
        }
    }

    /// Whether a turn of the worker ended after `since` (Unix ms): its Stop
    /// hook fired, or, without hooks, its transcript went idle.
    fn turn_ended_since(&self, worker_id: i64, since: i64) -> bool {
        self.store
            .recent_events(worker_id, 20)
            .unwrap_or_default()
            .iter()
            .any(|event| {
                event.ts > since
                    && matches!(
                        (event.source.as_str(), event.kind.as_str()),
                        ("hook", "stop") | ("transcript", "idle")
                    )
            })
    }

    /// Kills the worker's terminal and starts a new conversation (a new session
    /// id) whose first prompt points at the notes and the old transcript.
    fn restart_fresh(&self, worker: &Worker, agent: &AgentConfig) -> Result<Worker> {
        if let Some(term) = self.term(worker)? {
            self.mux.kill(&term)?;
        }
        let worker_dir = PathBuf::from(&worker.worker_dir);
        let outputs = outputs_dir(&worker_dir);
        let notes = notes_file(&worker_dir);
        let previous = self.transcript(worker);
        let original = worker_dir.join(PROMPT_FILE);
        let prompt_file = write_file(
            &worker_dir.join(REFRESH_PROMPT_FILE),
            &refresh_prompt(
                &worker.handle,
                &notes,
                original.exists().then_some(original.as_path()),
                previous.as_deref(),
            ),
        )?;
        let system_prompt_file = write_file(
            &worker_dir.join(SYSTEM_PROMPT_FILE),
            &system_prompt(&worker.handle, &outputs, &notes),
        )?;
        let settings = self.write_claude_settings(
            worker.id,
            &worker_dir,
            Path::new(&worker.dir),
            worker.repo.is_some(),
        )?;
        let session_id = agent.session_id.then(|| uuid::Uuid::new_v4().to_string());
        let payload = serde_json::json!({
            "session_id": worker.session_id,
            "transcript": previous.as_deref().map(path_string),
        })
        .to_string();
        self.store.start_session(worker.id, session_id.as_deref())?;
        self.store
            .record_event(worker.id, "synto", "refreshed", Some(&payload))?;
        let ctx = LaunchContext {
            worker_id: &worker.handle,
            worker_dir: &worker_dir,
            outputs_dir: &outputs,
            prompt_file: Some(&prompt_file),
            system_prompt_file: Some(&system_prompt_file),
            settings_file: Some(&settings),
            session_id: session_id.as_deref(),
            synto_exe: &self.exe,
        };
        self.launch(
            worker,
            agent,
            Path::new(&worker.dir),
            &ctx,
            LaunchMode::Start,
        )?;
        Ok(self.store.require_worker(worker.id)?)
    }

    /// Transcripts of the conversations the worker was refreshed from, oldest
    /// first.
    pub fn earlier_transcripts(&self, worker_id: i64) -> Result<Vec<PathBuf>> {
        Ok(self
            .store
            .events_of_kind(worker_id, "refreshed")?
            .iter()
            .filter_map(|event| {
                let payload: serde_json::Value =
                    serde_json::from_str(event.payload.as_deref()?).ok()?;
                payload["transcript"].as_str().map(PathBuf::from)
            })
            .collect())
    }

    /// Starts `synto refresh` for the worker in the background (see
    /// [`spawn_refresh`]).
    pub fn spawn_refresh(&self, worker: &Worker) -> Result<()> {
        spawn_refresh(&self.exe, self.home.root(), worker.id)
    }

    /// Deletes the worker: pane, worktree, synto's worker directory and its row.
    /// Its children stay, and move up to its parent.
    pub fn remove(&self, key: &str, opts: RemoveOptions) -> Result<()> {
        let worker = self.worker(key)?;
        let term = self.term(&worker)?;
        if worker.status.is_live() && term.is_some() && !opts.force {
            return Err(Error::Invalid(format!(
                "worker `{}` is {}; stop it first or pass --force",
                worker.handle, worker.status
            )));
        }
        if let Some(term) = term {
            self.mux.kill(&term)?;
        }
        if let Some(repo) = &worker.repo {
            let dir = Path::new(&worker.dir);
            if dir.exists() {
                worktree::remove(Path::new(repo), dir, opts.force)?;
            }
            if let (true, Some(branch)) = (opts.delete_branch, &worker.branch) {
                worktree::delete_branch(Path::new(repo), branch, opts.force)?;
            }
        }
        let worker_dir = Path::new(&worker.worker_dir);
        if worker_dir.starts_with(self.home.root()) && worker_dir.exists() {
            std::fs::remove_dir_all(worker_dir)
                .context(|| format!("remove {}", worker_dir.display()))?;
        }
        self.store.delete_worker(worker.id)?;
        Ok(())
    }

    /// Changes in the worker's worktree since it was created.
    pub fn diff(&self, key: &str) -> Result<String> {
        let worker = self.worker(key)?;
        let Some(base) = &worker.base_ref else {
            return Err(Error::Invalid(format!(
                "worker `{}` has no worktree",
                worker.handle
            )));
        };
        worktree::diff(Path::new(&worker.dir), base)
    }

    fn live_terms(&self) -> Result<LiveTerms> {
        let (instance, terms) = self.mux.live_terms()?;
        Ok(LiveTerms {
            instance,
            terms: terms
                .into_iter()
                .map(|info| (info.term.as_str().to_owned(), info))
                .collect(),
        })
    }
}

/// The running backend instance's terminals, by reference.
struct LiveTerms {
    instance: Option<String>,
    terms: HashMap<String, TermInfo>,
}

impl LiveTerms {
    /// The worker's terminal, unless it is gone or the reference belongs to
    /// a newer backend instance (references restart with every instance).
    fn get(&self, worker: &Worker) -> Option<&TermInfo> {
        if let (Some(theirs), Some(ours)) = (&worker.term_instance, &self.instance)
            && theirs != ours
        {
            return None;
        }
        self.terms.get(worker.term.as_deref()?)
    }
}

/// Where a new worker's worktree comes from.
struct Repo {
    /// The checkout asked for, which `HEAD` is resolved in. For a worker's
    /// child that is usually the parent's worktree.
    checkout: PathBuf,
    /// The repository's main worktree. Workers record this one: the checkout
    /// goes away when the parent is removed.
    main: PathBuf,
}

/// Files and worktrees created so far by `new_worker`, undone if it fails.
#[derive(Default)]
struct Created {
    worker_dir: Option<PathBuf>,
    worktree: Option<(PathBuf, PathBuf, String)>,
}

impl Created {
    fn undo(&self) {
        if let Some((repo, path, branch)) = &self.worktree {
            let _ = worktree::remove(repo, path, true);
            let _ = worktree::delete_branch(repo, branch, true);
        }
        if let Some(worker_dir) = &self.worker_dir {
            let _ = std::fs::remove_dir_all(worker_dir);
        }
    }
}

/// Runs `synto refresh <id>` in the background, detached from the caller so
/// it outlives it: the dashboard may quit, and a hook runs inside the very
/// pane the refresh kills. `nohup` shields it from that pane's hangup.
pub fn spawn_refresh(exe: &Path, home: &Path, worker_id: i64) -> Result<()> {
    let command = format!(
        "nohup {} refresh {worker_id} >/dev/null 2>&1 &",
        quote(&path_string(exe))
    );
    let status = Command::new("/bin/sh")
        .arg("-c")
        .arg(&command)
        .env("SYNTO_HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context(|| format!("run `{command}`"))?;
    if !status.success() {
        return Err(Error::Invalid(format!("`{command}` failed ({status})")));
    }
    Ok(())
}

/// Whether a Stop hook should start an automatic refresh: auto-refresh is on,
/// the context passed `auto_tokens`, no refresh is running (the checkpoint
/// turn's own Stop must not start another), and none failed recently.
pub fn auto_refresh_due(
    config: &crate::config::RefreshConfig,
    worker: &Worker,
    context: u64,
    last_failure: Option<i64>,
) -> bool {
    let now = now_millis();
    config.auto
        && context >= config.auto_tokens
        && worker
            .refreshing_since
            .is_none_or(|since| since < now - REFRESH_STALE_MS)
        && last_failure.is_none_or(|at| at < now - AUTO_RETRY_MS)
}

/// Typed into the worker before a refresh restarts it.
fn checkpoint_message(notes: &Path) -> String {
    format!(
        "[synto] Checkpoint before a refresh: you will continue in a fresh conversation that \
         starts from your notes, without this one. Update {} now so a fresh you can pick up \
         seamlessly: findings (with sources), decisions and why (including rejected options), \
         current state, open questions and next steps. Then reply \"notes updated\" and stop.",
        notes.display()
    )
}

/// First prompt of a refreshed worker's new conversation.
fn refresh_prompt(
    handle: &str,
    notes: &Path,
    original: Option<&Path>,
    previous: Option<&Path>,
) -> String {
    let mut text = format!(
        "You are synto worker `{handle}`, continuing in a fresh conversation: the previous one \
         was refreshed because it had grown long.\n\n\
         - Read your notes first: {}. They hold what you established so far. If the file is \
         missing or thin, rebuild them from the previous conversation.\n",
        notes.display()
    );
    if let Some(original) = original {
        text.push_str(&format!(
            "- The human's original request is in {}.\n",
            original.display()
        ));
    }
    if let Some(previous) = previous {
        text.push_str(&format!(
            "- The previous conversation is at {} (JSON lines). Search it for details the \
             notes lack rather than reading it whole.\n",
            previous.display()
        ));
    }
    text.push_str(
        "\nThen tell the human in a few lines where things stand and what is next, and wait for \
         their instructions.",
    );
    text
}

fn system_prompt(handle: &str, outputs: &Path, notes: &Path) -> String {
    format!(
        "You are running as synto worker `{handle}`; a human supervises many such workers from the \
         synto dashboard.\n\
         - Write deliverables (reports, designs, reviews) to {outputs} (also in $SYNTO_OUTPUTS).\n\
         - Keep running notes in {notes} (also in $SYNTO_NOTES): what you established (with \
         sources), decisions and why (including what you rejected), open questions and next \
         steps. Update them at milestones. When this conversation grows long, the human may \
         refresh you: you continue in a fresh conversation that starts from these notes.\n\
         - To delegate work to separate agents the human can watch, run \
         `synto new '<what it should do>'`; it prints the new worker's handle. Add \
         `--repo <path>` for a git worktree, `--agent <name>` to pick the agent. Ask each \
         worker to write its results to its outputs directory. Use this when the human asks \
         for workers or the work deserves its own worktree; your built-in sub-agents are fine \
         for quick lookups.\n\
         - Wait with `synto wait <handle>... --timeout 300`: once they stop working it prints \
         each worker's handle and status. If it times out (exit code 2) they are still \
         working: run it again. A worker reported as `waiting` is stuck on a question or \
         permission prompt: tell the human which one needs them rather than using its \
         unfinished output. `synto path <handle> --outputs` prints a worker's outputs \
         directory and `synto ls` lists workers. Prefer this over invoking other agent CLIs \
         directly.\n\
         - PRs you open with `gh pr create` are recorded for the human automatically; for a PR \
         opened any other way, run `synto pr add <url>`.\n",
        outputs = outputs.display(),
        notes = notes.display()
    )
}

/// Most words of `text` kept in a generated handle.
const SLUG_WORDS: usize = 4;
/// Longest generated handle prefix, in bytes.
const SLUG_LEN: usize = 32;

/// Handle prefix from free text: `"Survey HNSW-on-LSM designs"` ->
/// `survey-hnsw-on-lsm`. Falls back to `worker`.
pub fn slugify(text: &str) -> String {
    let mut slug = String::new();
    let words = text
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .take(SLUG_WORDS);
    for word in words {
        if !slug.is_empty() && slug.len() + 1 + word.len() > SLUG_LEN {
            break;
        }
        if !slug.is_empty() {
            slug.push('-');
        }
        slug.push_str(&word.to_ascii_lowercase());
        slug.truncate(SLUG_LEN);
    }
    if slug.is_empty() {
        "worker".to_owned()
    } else {
        slug
    }
}

/// Longest default title, in characters.
const TITLE_LEN: usize = 80;

/// The prompt's first non-empty line, shortened.
pub fn default_title(prompt: &str) -> Option<String> {
    let line = prompt
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    if line.chars().count() <= TITLE_LEN {
        return Some(line.to_owned());
    }
    let mut title: String = line.chars().take(TITLE_LEN - 1).collect();
    title.push('…');
    Some(title)
}

/// Session names are typed on the command line (`synto attach NAME`).
fn validate_session(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name.len() <= 32
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
    if valid {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "invalid session name `{name}`: use letters, digits, `.`, `_` and `-` (max 32)"
        )))
    }
}

fn validate_handle(handle: &str) -> Result<()> {
    let valid = !handle.is_empty()
        && handle.len() <= 64
        && handle.starts_with(|c: char| c.is_ascii_alphanumeric())
        && !handle.ends_with('/')
        && !handle.contains("..")
        && !handle.contains("//")
        && !handle.bytes().all(|b| b.is_ascii_digit())
        && handle
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-/".contains(c));
    if valid {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "invalid handle `{handle}`: use letters, digits, `.`, `_`, `-` and `/` (max 64, \
             not only digits)"
        )))
    }
}

fn dir_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "repo".to_owned())
}

fn create_dir(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path).context(|| format!("create {}", path.display()))
}

fn write_file(path: &Path, contents: &str) -> Result<PathBuf> {
    std::fs::write(path, contents).context(|| format!("write {}", path.display()))?;
    Ok(path.to_path_buf())
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::process::Command;

    use synto_mux::MuxError;

    use super::*;
    use crate::config::{DEFAULT_CONFIG, EditorConfig};
    use crate::worktree::tests::temp_repo;

    /// (window name, dir, command, env) of one `spawn` call.
    type Spawned = (String, PathBuf, String, Vec<(String, String)>);

    #[derive(Default)]
    struct FakeMux {
        terms: RefCell<Vec<TermInfo>>,
        spawned: RefCell<Vec<Spawned>>,
        sent: RefCell<Vec<(String, String)>>,
        fail_spawn: bool,
        /// Bumped to simulate the backend restarting.
        server: std::cell::Cell<u32>,
    }

    impl Mux for FakeMux {
        fn spawn(&self, spec: &SpawnSpec<'_>) -> synto_mux::Result<TermRef> {
            if self.fail_spawn {
                return Err(MuxError::Failed {
                    cmd: "spawn".to_owned(),
                    stderr: "boom".to_owned(),
                });
            }
            let n = self.spawned.borrow().len();
            self.spawned.borrow_mut().push((
                spec.name.to_owned(),
                spec.dir.to_path_buf(),
                spec.command.to_owned(),
                spec.env.to_vec(),
            ));
            let term = TermRef::new(format!("%{n}"));
            self.terms.borrow_mut().push(TermInfo {
                term: term.clone(),
                dead: false,
                current_command: "agent".to_owned(),
            });
            Ok(term)
        }

        fn instance(&self) -> synto_mux::Result<Option<String>> {
            Ok(Some(format!("server-{}", self.server.get())))
        }

        fn ensure_term(&self, name: &str, command: &str) -> synto_mux::Result<TermRef> {
            // An existing terminal of that name is reused.
            if let Some(n) = self
                .spawned
                .borrow()
                .iter()
                .position(|(existing, ..)| existing == name)
            {
                return Ok(TermRef::new(format!("%{n}")));
            }
            self.spawn(&SpawnSpec {
                name,
                dir: Path::new("/"),
                command,
                env: &[],
            })
        }

        fn terms(&self) -> synto_mux::Result<Vec<TermInfo>> {
            Ok(self.terms.borrow().clone())
        }

        fn capture(&self, term: &TermRef, _lines: usize) -> synto_mux::Result<String> {
            Ok(format!("screen of {term}"))
        }

        fn send_text(&self, term: &TermRef, text: &str) -> synto_mux::Result<()> {
            self.sent
                .borrow_mut()
                .push((term.to_string(), text.to_owned()));
            Ok(())
        }

        fn kill(&self, term: &TermRef) -> synto_mux::Result<()> {
            self.terms.borrow_mut().retain(|info| info.term != *term);
            Ok(())
        }

        fn copy(&self, _text: &str) -> synto_mux::Result<()> {
            Ok(())
        }

        fn new_dashboard(
            &self,
            _dir: &Path,
            _command: &dyn Fn(&str) -> String,
            _status_line: bool,
        ) -> synto_mux::Result<String> {
            Ok("dashboard".to_owned())
        }

        fn enter_dashboard(&self, _dashboard: &str) -> synto_mux::Result<Option<Command>> {
            Ok(None)
        }

        fn close_dashboard(&self, _dashboard: &str) -> synto_mux::Result<()> {
            Ok(())
        }

        fn sync_dashboard(
            &self,
            _dashboard: &str,
            _shown: &[TermRef],
            _hidden: &[TermRef],
        ) -> synto_mux::Result<()> {
            Ok(())
        }

        fn show(&self, _dashboard: &str, _term: &TermRef) -> synto_mux::Result<()> {
            Ok(())
        }

        fn set_status(
            &self,
            _dashboard: &str,
            _summary: &synto_mux::Summary,
        ) -> synto_mux::Result<()> {
            Ok(())
        }

        fn back_keys(&self) -> Option<String> {
            None
        }

        fn dashboard_visible(&self) -> Option<bool> {
            None
        }
    }

    struct Fixture {
        _home: tempfile::TempDir,
        synto: Synto<FakeMux>,
    }

    fn fixture_with(mux: FakeMux, extra_config: &str) -> Fixture {
        let home_dir = tempfile::tempdir().unwrap();
        let home = Home::at(home_dir.path());
        let config = Config::parse(&format!("{DEFAULT_CONFIG}\n{extra_config}")).unwrap();
        let synto = Synto::with_parts(
            home,
            config,
            Store::open_in_memory().unwrap(),
            mux,
            PathBuf::from("/opt/synto"),
        );
        Fixture {
            _home: home_dir,
            synto,
        }
    }

    fn fixture() -> Fixture {
        fixture_with(FakeMux::default(), "")
    }

    /// Like [`fixture`], with the database in a file so another thread (a
    /// stand-in for the worker's hooks) can write to it.
    fn fixture_on_disk() -> Fixture {
        let home_dir = tempfile::tempdir().unwrap();
        let home = Home::at(home_dir.path());
        let synto = Synto::with_parts(
            home.clone(),
            Config::parse(DEFAULT_CONFIG).unwrap(),
            Store::open(&home.db()).unwrap(),
            FakeMux::default(),
            PathBuf::from("/opt/synto"),
        );
        Fixture {
            _home: home_dir,
            synto,
        }
    }

    /// A Claude worker with an earlier transcript, idle between turns.
    fn idle_claude_worker(synto: &Synto<FakeMux>) -> Worker {
        let worker = synto.new_worker(req("r", "claude")).unwrap();
        synto
            .store
            .set_session(worker.id, None, Some("/t/old.jsonl"))
            .unwrap();
        synto
            .store
            .set_status(worker.id, Status::Idle, None)
            .unwrap();
        synto.store.require_worker(worker.id).unwrap()
    }

    #[test]
    fn refresh_now_restarts_in_a_fresh_session() {
        let f = fixture();
        let before = idle_claude_worker(&f.synto);
        let after = f.synto.refresh("r", RefreshOptions { now: true }).unwrap();

        assert_ne!(after.session_id, before.session_id);
        assert_eq!(
            after.transcript_path, None,
            "the new session reports its own"
        );
        assert_eq!(after.refreshing_since, None, "the mark is cleared");
        assert_eq!(after.status, Status::Starting);
        assert!(
            f.synto.mux.sent.borrow().is_empty(),
            "--now skips the checkpoint"
        );

        let panes = f.synto.mux.terms.borrow();
        assert_eq!(
            panes.iter().map(|p| p.term.as_str()).collect::<Vec<_>>(),
            ["%1"],
            "old pane killed, new one running"
        );
        let spawned = f.synto.mux.spawned.borrow();
        let (_, _, command, env) = &spawned[1];
        let new_session = after.session_id.as_deref().unwrap();
        assert!(
            command.contains(&format!("--session-id {new_session}")),
            "{command}"
        );
        assert!(command.contains(REFRESH_PROMPT_FILE), "{command}");
        let worker_dir = Path::new(&after.worker_dir);
        let notes = notes_file(worker_dir);
        assert!(env.contains(&("SYNTO_NOTES".to_owned(), path_string(&notes))));

        let prompt = std::fs::read_to_string(worker_dir.join(REFRESH_PROMPT_FILE)).unwrap();
        assert!(prompt.contains(&notes.display().to_string()), "{prompt}");
        assert!(prompt.contains("/t/old.jsonl"), "{prompt}");
        assert!(prompt.contains(PROMPT_FILE), "{prompt}");
        let system = std::fs::read_to_string(worker_dir.join(SYSTEM_PROMPT_FILE)).unwrap();
        assert!(system.contains(&notes.display().to_string()), "{system}");

        assert_eq!(
            f.synto.earlier_transcripts(after.id).unwrap(),
            [PathBuf::from("/t/old.jsonl")]
        );
    }

    #[test]
    fn refresh_checkpoints_notes_before_restarting() {
        let f = fixture_on_disk();
        let worker = idle_claude_worker(&f.synto);
        let db = f.synto.home.db();
        // The worker's Stop hook, once synto has asked for the checkpoint.
        let hook = std::thread::spawn(move || {
            let store = Store::open(&db).unwrap();
            while store
                .events_of_kind(worker.id, "checkpoint")
                .unwrap()
                .is_empty()
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(5));
            store.record_event(worker.id, "hook", "stop", None).unwrap();
        });

        let after = f.synto.refresh("r", RefreshOptions::default()).unwrap();
        hook.join().unwrap();

        let sent = f.synto.mux.sent.borrow();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "%0", "checkpoint goes to the old pane");
        assert!(sent[0].1.contains("notes.md"), "{}", sent[0].1);
        assert_ne!(after.session_id, worker.session_id);
        assert_eq!(f.synto.mux.spawned.borrow().len(), 2);
    }

    #[test]
    fn refresh_gives_up_when_the_worker_stops() {
        let f = fixture_on_disk();
        let worker = idle_claude_worker(&f.synto);
        f.synto
            .store
            .set_status(worker.id, Status::Running, None)
            .unwrap();
        let db = f.synto.home.db();
        let stopper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            let store = Store::open(&db).unwrap();
            store
                .set_status(worker.id, Status::Exited, Some(0))
                .unwrap();
        });

        let err = f.synto.refresh("r", RefreshOptions::default()).unwrap_err();
        stopper.join().unwrap();
        assert!(err.to_string().contains("stopped"), "{err}");
        let after = f.synto.store.require_worker(worker.id).unwrap();
        assert_eq!(
            after.refreshing_since, None,
            "the mark is cleared on failure"
        );
        assert_eq!(after.session_id, worker.session_id, "nothing restarted");
        assert_eq!(
            f.synto
                .store
                .events_of_kind(worker.id, "refresh-failed")
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn refresh_needs_claude_and_no_refresh_in_progress() {
        let f = fixture();
        f.synto.new_worker(req("sh", "shell")).unwrap();
        let err = f
            .synto
            .refresh("sh", RefreshOptions::default())
            .unwrap_err();
        assert!(err.to_string().contains("only Claude"), "{err}");

        let worker = idle_claude_worker(&f.synto);
        assert!(f.synto.store.claim_refresh(worker.id, 0).unwrap());
        let err = f.synto.refresh("r", RefreshOptions::default()).unwrap_err();
        assert!(err.to_string().contains("already being refreshed"), "{err}");
        assert!(
            f.synto
                .store
                .require_worker(worker.id)
                .unwrap()
                .refreshing_since
                .is_some(),
            "another refresher's mark is left alone"
        );
    }

    #[test]
    fn auto_refresh_is_opt_in_and_never_doubles_up() {
        let f = fixture();
        let worker = idle_claude_worker(&f.synto);
        let mut config = crate::config::RefreshConfig::default();
        let big = config.auto_tokens;
        assert!(
            !auto_refresh_due(&config, &worker, big, None),
            "off by default"
        );
        config.auto = true;
        assert!(auto_refresh_due(&config, &worker, big, None));
        assert!(!auto_refresh_due(&config, &worker, big - 1, None));
        let refreshing = Worker {
            refreshing_since: Some(now_millis()),
            ..worker.clone()
        };
        assert!(!auto_refresh_due(&config, &refreshing, big, None));
        assert!(!auto_refresh_due(&config, &worker, big, Some(now_millis())));
        assert!(auto_refresh_due(
            &config,
            &worker,
            big,
            Some(now_millis() - AUTO_RETRY_MS - 1)
        ));
    }

    /// A request with an explicit handle, so tests can refer to it.
    fn req(handle: &str, agent: &str) -> NewWorkerRequest {
        NewWorkerRequest {
            handle: Some(handle.to_owned()),
            agent: Some(agent.to_owned()),
            prompt: Some("do the thing".to_owned()),
            ..Default::default()
        }
    }

    #[test]
    fn new_claude_worker_in_scratch_dir() {
        let f = fixture();
        let worker = f.synto.new_worker(req("research/a", "claude")).unwrap();
        assert_eq!(worker.status, Status::Starting);
        assert_eq!(worker.term.as_deref(), Some("%0"));
        assert!(worker.session_id.is_some());
        assert!(worker.dir.ends_with("workers/research-a/work"));

        let worker_dir = Path::new(&worker.worker_dir);
        assert!(worker_dir.join("outputs").is_dir());
        assert_eq!(
            std::fs::read_to_string(worker_dir.join(PROMPT_FILE)).unwrap(),
            "do the thing"
        );
        let settings = std::fs::read_to_string(worker_dir.join(CLAUDE_SETTINGS_FILE)).unwrap();
        assert!(settings.contains("/opt/synto hook stop"));

        let spawned = f.synto.mux.spawned.borrow();
        let (name, dir, command, env) = &spawned[0];
        assert_eq!(name, "research/a");
        assert_eq!(dir, Path::new(&worker.dir));
        assert!(command.starts_with("claude --settings "), "{command}");
        assert!(command.contains("--session-id"));
        assert!(env.contains(&(WORKER_ENV.to_owned(), worker.id.to_string())));
    }

    #[test]
    fn handle_and_title_come_from_the_prompt() {
        let f = fixture();
        let worker = f
            .synto
            .new_worker(NewWorkerRequest {
                prompt: Some("\n  Survey HNSW-on-LSM designs for RDB\nmore detail".to_owned()),
                agent: Some("shell".to_owned()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(worker.handle, "survey-hnsw-on-lsm-1");
        assert_eq!(worker.name(), "Survey HNSW-on-LSM designs for RDB");
        assert!(worker.dir.ends_with("workers/survey-hnsw-on-lsm-1/work"));

        let bare = f
            .synto
            .new_worker(NewWorkerRequest {
                agent: Some("shell".to_owned()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            (bare.handle.as_str(), bare.title.as_deref()),
            ("worker-2", None)
        );

        // Lookup by id or handle; rename changes only the title.
        assert_eq!(f.synto.worker("2").unwrap().id, bare.id);
        let renamed = f
            .synto
            .rename("worker-2", Some("  Index research "))
            .unwrap();
        assert_eq!(
            (renamed.name(), renamed.handle.as_str()),
            ("Index research", "worker-2")
        );
        assert_eq!(f.synto.rename("2", Some("")).unwrap().name(), "worker-2");
    }

    #[test]
    fn slugs_and_titles() {
        assert_eq!(slugify("Survey HNSW-on-LSM designs"), "survey-hnsw-on-lsm");
        assert_eq!(slugify("  ¿Qué? fix  bug!! "), "qu-fix-bug");
        assert_eq!(slugify("!!!"), "worker");
        assert_eq!(slugify(""), "worker");
        let long = slugify("supercalifragilisticexpialidocious-and-more words");
        assert!(long.len() <= SLUG_LEN, "{long}");
        assert_eq!(
            default_title("\n\n  first line \nsecond").as_deref(),
            Some("first line")
        );
        assert_eq!(default_title("   \n"), None);
        let title = default_title(&"x".repeat(200)).unwrap();
        assert_eq!(title.chars().count(), TITLE_LEN);
    }

    #[test]
    fn generic_agents_start_running() {
        let f = fixture();
        let worker = f.synto.new_worker(req("s", "shell")).unwrap();
        assert_eq!(worker.status, Status::Running);
        assert!(
            !Path::new(&worker.worker_dir)
                .join(CLAUDE_SETTINGS_FILE)
                .exists()
        );
    }

    #[test]
    fn rejects_bad_ids_duplicates_and_unknown_agents() {
        let f = fixture();
        for handle in ["", "/a", "a/", "a b", "a/../b", "-a", "123"] {
            assert!(
                f.synto.new_worker(req(handle, "shell")).is_err(),
                "{handle:?}"
            );
        }
        f.synto.new_worker(req("a", "shell")).unwrap();
        assert!(f.synto.new_worker(req("a", "shell")).is_err());
        assert!(f.synto.new_worker(req("b", "nope")).is_err());
    }

    #[test]
    fn failed_spawn_rolls_back() {
        let f = fixture_with(
            FakeMux {
                fail_spawn: true,
                ..Default::default()
            },
            "",
        );
        assert!(f.synto.new_worker(req("a", "claude")).is_err());
        assert!(f.synto.store.get_by_handle("a").unwrap().is_none());
        assert!(!f.synto.home.worker_dir("a").exists());
    }

    #[test]
    fn workers_join_sessions_by_parent_choice_or_recency() {
        let f = fixture();
        let in_session = |handle: &str, session: SessionChoice| NewWorkerRequest {
            session,
            ..req(handle, "shell")
        };
        // Nothing yet: Auto starts session 0.
        let a = f.synto.new_worker(req("a", "shell")).unwrap();
        assert_eq!(a.session, "0");
        let b = f
            .synto
            .new_worker(in_session("b", SessionChoice::New))
            .unwrap();
        assert_eq!(b.session, "1");
        // Auto joins the most recently active session (1, just created).
        assert_eq!(f.synto.new_worker(req("c", "shell")).unwrap().session, "1");
        // A child joins its parent's session whatever it asks for.
        let child = NewWorkerRequest {
            parent: Some("a".to_owned()),
            ..in_session("a-child", SessionChoice::New)
        };
        assert_eq!(f.synto.new_worker(child).unwrap().session, "0");
        let named = in_session("d", SessionChoice::Named("work".to_owned()));
        assert_eq!(f.synto.new_worker(named).unwrap().session, "work");
        let bad = in_session("e", SessionChoice::Named("no spaces".to_owned()));
        assert!(f.synto.new_worker(bad).is_err());
    }

    #[test]
    fn limits_depth_children_and_running() {
        let f = fixture();
        f.synto.new_worker(req("root", "shell")).unwrap();
        let child = |id: &str, parent: &str| NewWorkerRequest {
            parent: Some(parent.to_owned()),
            ..req(id, "shell")
        };
        f.synto.new_worker(child("c1", "root")).unwrap();
        f.synto.new_worker(child("g1", "c1")).unwrap();
        let err = f.synto.new_worker(child("gg1", "g1")).unwrap_err();
        assert!(err.to_string().contains("max_depth"), "{err}");

        let f = fixture();
        f.synto.new_worker(req("p", "shell")).unwrap();
        for i in 0..8 {
            f.synto.new_worker(child(&format!("k{i}"), "p")).unwrap();
        }
        let err = f.synto.new_worker(child("k8", "p")).unwrap_err();
        assert!(err.to_string().contains("max_children"), "{err}");
    }

    #[test]
    fn max_running_counts_live_workers() {
        let f = fixture();
        let mut synto = f.synto;
        synto.config.limits.max_running = 1;
        synto.new_worker(req("a", "shell")).unwrap();
        assert!(synto.new_worker(req("b", "shell")).is_err());
        synto.stop("a").unwrap();
        synto.new_worker(req("b", "shell")).unwrap();
    }

    #[test]
    fn reconcile_marks_missing_and_dead_panes() {
        let f = fixture();
        f.synto.new_worker(req("gone", "shell")).unwrap();
        f.synto.new_worker(req("dead", "shell")).unwrap();
        f.synto.new_worker(req("ok", "shell")).unwrap();
        {
            let mut panes = f.synto.mux.terms.borrow_mut();
            panes.retain(|p| p.term.as_str() != "%0");
            panes
                .iter_mut()
                .find(|p| p.term.as_str() == "%1")
                .unwrap()
                .dead = true;
        }
        let statuses: Vec<_> = f
            .synto
            .workers()
            .unwrap()
            .into_iter()
            .map(|t| (t.handle, t.status))
            .collect();
        assert_eq!(
            statuses,
            [
                ("gone".to_owned(), Status::Killed),
                ("dead".to_owned(), Status::Exited),
                ("ok".to_owned(), Status::Running),
            ]
        );
    }

    #[test]
    fn stop_resume_send() {
        let f = fixture();
        let worker = f.synto.new_worker(req("a", "claude")).unwrap();
        f.synto.send("a", "hello").unwrap();
        assert_eq!(
            f.synto.mux.sent.borrow()[0],
            ("%0".to_owned(), "hello".to_owned())
        );

        // Resuming a live worker is a no-op.
        assert_eq!(f.synto.resume("a").unwrap().term.as_deref(), Some("%0"));

        f.synto.stop("a").unwrap();
        assert_eq!(f.synto.worker("a").unwrap().status, Status::Killed);
        assert!(f.synto.send("a", "hello").is_err());

        let resumed = f.synto.resume("a").unwrap();
        assert_eq!(resumed.status, Status::Starting);
        assert_eq!(resumed.term.as_deref(), Some("%1"));
        let spawned = f.synto.mux.spawned.borrow();
        let command = &spawned[1].2;
        let resume_flag = format!("--resume {}", worker.session_id.unwrap());
        assert!(command.contains(&resume_flag), "{command}");
    }

    #[test]
    fn remove_requires_force_while_running() {
        let f = fixture();
        let worker = f.synto.new_worker(req("a", "shell")).unwrap();
        assert!(f.synto.remove("a", RemoveOptions::default()).is_err());
        f.synto
            .remove(
                "a",
                RemoveOptions {
                    force: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(f.synto.store.get_by_handle("a").unwrap().is_none());
        assert!(!Path::new(&worker.worker_dir).exists());
        assert!(f.synto.mux.terms.borrow().is_empty());
    }

    #[test]
    fn worktree_worker_lifecycle() {
        let repo = temp_repo();
        let f = fixture();
        let worker = f
            .synto
            .new_worker(NewWorkerRequest {
                repo: Some(repo.path().to_path_buf()),
                ..req("feat/x", "shell")
            })
            .unwrap();
        assert_eq!(worker.branch.as_deref(), Some("synto/feat/x"));
        let repo_name = repo.path().file_name().unwrap().to_string_lossy();
        assert_eq!(worker.project.as_deref(), Some(repo_name.as_ref()));
        let dir = Path::new(&worker.dir);
        assert!(dir.join("a.txt").exists());

        std::fs::write(dir.join("a.txt"), "changed\n").unwrap();
        assert!(f.synto.diff("feat/x").unwrap().contains("+changed"));

        f.synto.stop("feat/x").unwrap();
        assert!(
            f.synto.remove("feat/x", RemoveOptions::default()).is_err(),
            "dirty worktree"
        );
        f.synto
            .remove(
                "feat/x",
                RemoveOptions {
                    force: true,
                    delete_branch: true,
                },
            )
            .unwrap();
        assert!(!dir.exists());
        assert!(worktree::resolve(repo.path(), "synto/feat/x").is_err());
    }

    #[test]
    fn child_worktree_outlives_its_parent() {
        let repo = temp_repo();
        let f = fixture();
        let parent = f
            .synto
            .new_worker(NewWorkerRequest {
                repo: Some(repo.path().to_path_buf()),
                ..req("parent", "shell")
            })
            .unwrap();
        let parent_dir = PathBuf::from(&parent.dir);
        std::fs::write(parent_dir.join("a.txt"), "parent\n").unwrap();
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&parent_dir)
                .args(["commit", "-q", "-am", "parent"])
                .status()
                .unwrap()
                .success()
        );

        // As when an agent runs `synto new` in its own worktree.
        let child = f
            .synto
            .new_worker(NewWorkerRequest {
                repo: Some(parent_dir.clone()),
                parent: Some("parent".to_owned()),
                ..req("child", "shell")
            })
            .unwrap();
        assert_eq!(child.repo, parent.repo);
        let child_dir = Path::new(&child.dir);
        assert_eq!(
            std::fs::read_to_string(child_dir.join("a.txt")).unwrap(),
            "parent\n",
            "starts from the parent's HEAD"
        );

        let opts = RemoveOptions {
            force: true,
            delete_branch: true,
        };
        f.synto.remove("parent", opts).unwrap();
        assert!(!parent_dir.exists());
        f.synto.remove("child", opts).unwrap();
        assert!(!child_dir.exists());
        assert!(worktree::resolve(repo.path(), "synto/child").is_err());
    }

    #[test]
    fn claude_worktree_gets_local_hooks_outside_git() {
        let repo = temp_repo();
        let f = fixture();
        let worker = f
            .synto
            .new_worker(NewWorkerRequest {
                repo: Some(repo.path().to_path_buf()),
                ..req("c", "claude")
            })
            .unwrap();
        let dir = Path::new(&worker.dir);
        let local = std::fs::read_to_string(dir.join(CLAUDE_LOCAL_SETTINGS_FILE)).unwrap();
        assert!(local.contains(&format!("/opt/synto hook stop --worker {}", worker.id)));
        assert!(claude::is_synto_settings(&local));
        // Excluded, so the worktree stays clean and removes without --force.
        let diff = worktree::diff(dir, worker.base_ref.as_deref().unwrap()).unwrap();
        assert!(diff.starts_with("No changes"), "{diff}");

        // Resume rewrites it, and does not list the exclude pattern twice.
        f.synto.stop("c").unwrap();
        f.synto.resume("c").unwrap();
        let exclude = std::fs::read_to_string(repo.path().join(".git/info/exclude")).unwrap();
        assert_eq!(exclude.matches(CLAUDE_LOCAL_SETTINGS_FILE).count(), 1);
        // ...and the resumed conversation gets synto's instructions again.
        let resumed = f.synto.mux.spawned.borrow().last().unwrap().2.clone();
        assert!(resumed.contains("--resume"), "{resumed}");
        assert!(resumed.contains("--append-system-prompt"), "{resumed}");

        f.synto.stop("c").unwrap();
        f.synto.remove("c", RemoveOptions::default()).unwrap();
        assert!(!dir.exists());
    }

    #[test]
    fn keeps_a_local_settings_file_it_did_not_write() {
        let repo = temp_repo();
        let theirs = r#"{"permissions": {"allow": ["Bash"]}}"#;
        std::fs::create_dir(repo.path().join(".claude")).unwrap();
        std::fs::write(repo.path().join(CLAUDE_LOCAL_SETTINGS_FILE), theirs).unwrap();
        for args in [&["add", "-f", "."][..], &["commit", "-q", "-m", "settings"]] {
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(repo.path())
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let f = fixture();
        let worker = f
            .synto
            .new_worker(NewWorkerRequest {
                repo: Some(repo.path().to_path_buf()),
                ..req("c", "claude")
            })
            .unwrap();
        let local = Path::new(&worker.dir).join(CLAUDE_LOCAL_SETTINGS_FILE);
        assert_eq!(std::fs::read_to_string(local).unwrap(), theirs);
        assert!(
            Path::new(&worker.worker_dir)
                .join(CLAUDE_SETTINGS_FILE)
                .exists()
        );
    }

    #[test]
    fn terminal_editor_opens_in_a_window() {
        let mut f = fixture();
        f.synto.config.editor = EditorConfig {
            command: Some("nvim -O".to_owned()),
            terminal: Some(true),
        };
        let worker = f.synto.new_worker(req("e", "shell")).unwrap();
        let opened = f
            .synto
            .open_editor(&worker, Path::new("/repo dir"))
            .unwrap();
        assert!(matches!(opened, Opened::Terminal(_)));
        let spawned = f.synto.mux.spawned.borrow();
        let (name, dir, command, _) = spawned.last().unwrap();
        assert_eq!(name, "edit/e");
        assert_eq!(dir, Path::new("/repo dir"));
        assert_eq!(command, "nvim -O '/repo dir'");
        // Not a worker: the editor's window never changes worker state.
        drop(spawned);
        assert_eq!(f.synto.worker("e").unwrap().term, worker.term);
    }

    #[test]
    fn system_prompt_teaches_waiting_that_survives_timeouts() {
        let text = system_prompt("w", Path::new("/o"), Path::new("/n.md"));
        assert!(text.contains("synto wait <handle>... --timeout 300"));
        assert!(text.contains("run it again"));
        assert!(text.contains("`waiting`"));
    }

    #[test]
    fn shell_opens_once_per_worker_in_its_dir() {
        let f = fixture();
        let worker = f.synto.new_worker(req("sh", "shell")).unwrap();
        let dir = Path::new("/work/it's here");
        let first = f.synto.open_shell(&worker, dir).unwrap();
        assert_eq!(f.synto.open_shell(&worker, dir).unwrap(), first);
        let spawned = f.synto.mux.spawned.borrow();
        let (name, _, command, _) = spawned.last().unwrap();
        assert_eq!(name, "sh/sh");
        assert!(command.starts_with(&format!("cd {} && exec", quote("/work/it's here"))));
    }

    #[test]
    fn gui_editor_runs_in_the_background() {
        let mut f = fixture();
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("opened");
        f.synto.config.editor = EditorConfig {
            command: Some(format!("sh -c 'pwd > {}' --", marker.display())),
            terminal: Some(false),
        };
        let worker = f.synto.new_worker(req("g", "shell")).unwrap();
        let spawned_before = f.synto.mux.spawned.borrow().len();
        assert_eq!(
            f.synto.open_editor(&worker, dir.path()).unwrap(),
            Opened::Background
        );
        assert_eq!(f.synto.mux.spawned.borrow().len(), spawned_before);
        for _ in 0..50 {
            if marker.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(marker.exists());
    }

    #[test]
    fn transcript_drives_status_when_hooks_are_silent() {
        let mut f = fixture();
        let claude_dir = tempfile::tempdir().unwrap();
        f.synto.claude_dir = Some(claude_dir.path().to_path_buf());
        let worker = f.synto.new_worker(req("t", "claude")).unwrap();
        assert_eq!(worker.status, Status::Starting);
        let project = claude_dir.path().join("projects/-some-dir");
        std::fs::create_dir_all(&project).unwrap();
        let transcript = project.join(format!("{}.jsonl", worker.session_id.unwrap()));
        let write = |stop_reason: &str| {
            let line = serde_json::json!({
                "type": "assistant",
                "message": {"stop_reason": stop_reason},
            });
            std::fs::write(&transcript, format!("{line}\n")).unwrap();
        };
        let status = || f.synto.worker("t").unwrap().status;

        // No transcript yet: unchanged.
        f.synto.reconcile().unwrap();
        assert_eq!(status(), Status::Starting);
        write("tool_use");
        f.synto.reconcile().unwrap();
        assert_eq!(status(), Status::Running);
        write("end_turn");
        f.synto.reconcile().unwrap();
        assert_eq!(status(), Status::Idle);

        // Once a hook reports the transcript, hooks own the status.
        let id = f.synto.worker("t").unwrap().id;
        f.synto
            .store
            .set_session(id, None, Some(&transcript.to_string_lossy()))
            .unwrap();
        f.synto.store.set_status(id, Status::Waiting, None).unwrap();
        f.synto.reconcile().unwrap();
        assert_eq!(status(), Status::Waiting);
    }

    #[test]
    fn restarted_server_loses_panes_and_resume_lost_restores_them() {
        let f = fixture();
        let old = f.synto.new_worker(req("old", "shell")).unwrap();
        let stopped = f.synto.new_worker(req("stopped", "shell")).unwrap();
        f.synto.stop("stopped").unwrap();
        assert_eq!(old.term_instance.as_deref(), Some("server-0"));

        // Reboot: a new server whose first pane reuses the old worker's id.
        f.synto.mux.server.set(1);
        {
            let mut panes = f.synto.mux.terms.borrow_mut();
            panes.clear();
            panes.push(TermInfo {
                term: TermRef::new(old.term.clone().unwrap()),
                dead: false,
                current_command: "synto".to_owned(),
            });
        }
        f.synto.reconcile().unwrap();
        assert_eq!(f.synto.worker("old").unwrap().status, Status::Killed);
        assert!(
            f.synto
                .term(&f.synto.worker("old").unwrap())
                .unwrap()
                .is_none()
        );

        let resumed = f.synto.resume_lost(None).unwrap();
        let handles: Vec<_> = resumed.iter().map(|(handle, _)| handle.as_str()).collect();
        assert_eq!(
            handles,
            ["old"],
            "a worker stopped by the user stays stopped"
        );
        let worker = resumed[0].1.as_ref().unwrap();
        assert_eq!(worker.status, Status::Running);
        assert_eq!(worker.term_instance.as_deref(), Some("server-1"));
        assert_eq!(f.synto.worker("stopped").unwrap().status, Status::Killed);
        assert!(f.synto.resume_lost(None).unwrap().is_empty());
        assert_eq!(stopped.handle, "stopped");
    }

    #[test]
    fn prs_are_recorded_per_worker() {
        let f = fixture();
        let worker = f.synto.new_worker(req("p", "shell")).unwrap();
        let (_, pr) = f
            .synto
            .add_pr("p", "https://github.example.com/o/r/pull/5/files")
            .unwrap();
        assert_eq!(pr.url, "https://github.example.com/o/r/pull/5");
        assert!(
            !f.synto.record_prs(worker.id, &[pr]).unwrap(),
            "already known"
        );
        assert_eq!(f.synto.store.prs(worker.id).unwrap().len(), 1);
        assert!(
            f.synto
                .add_pr("p", "https://github.example.com/o/r/issues/5")
                .is_err()
        );
    }
}
