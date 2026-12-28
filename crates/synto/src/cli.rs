//! Implementations of the scriptable subcommands.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use synto_core::ops::{RefreshOptions, RemoveOptions, worker_from_env};
use synto_core::{NewWorkerRequest, SessionChoice, Synto, claude};
use synto_store::Status;

use crate::view::{age, glyph, tree, worker_json};

#[derive(clap::Args)]
pub struct NewArgs {
    /// What the agent should do. Its first line becomes the worker's title.
    #[arg(conflicts_with = "prompt_file")]
    prompt: Option<String>,
    /// Read the initial prompt from a file (`-` for stdin).
    #[arg(long)]
    prompt_file: Option<PathBuf>,
    /// Agent from config.toml (default: `default_agent`).
    #[arg(short, long)]
    agent: Option<String>,
    /// Create a git worktree of this repository for the worker.
    #[arg(short, long)]
    repo: Option<PathBuf>,
    /// Worktree branch name (default: `synto/<handle>`).
    #[arg(long, requires = "repo")]
    branch: Option<String>,
    /// Commit the worktree starts from (default: the repo's HEAD).
    #[arg(long, requires = "repo")]
    base: Option<String>,
    /// Display name (default: the prompt's first line).
    #[arg(long)]
    title: Option<String>,
    /// Exact handle instead of a generated one (letters, digits, `._-/`).
    #[arg(long)]
    handle: Option<String>,
    /// Group label shown in the dashboard (default: repo name or parent's).
    #[arg(long)]
    project: Option<String>,
    /// Parent worker (default: `$SYNTO_WORKER`, i.e. the worker running this).
    #[arg(long, conflicts_with = "no_parent")]
    parent: Option<String>,
    /// Don't make `$SYNTO_WORKER` the parent.
    #[arg(long)]
    no_parent: bool,
    /// Session to add the worker to, created if new (default: the parent's,
    /// else the most recently active one). A child always joins its parent's.
    #[arg(long)]
    session: Option<String>,
    /// Jump to the new worker's window.
    #[arg(long)]
    jump: bool,
}

pub fn new(synto: &Synto, args: NewArgs) -> anyhow::Result<()> {
    let prompt = match (&args.prompt, &args.prompt_file) {
        (Some(prompt), _) => Some(prompt.clone()),
        (None, Some(path)) => Some(crate::read_prompt_file(path)?),
        (None, None) => None,
    };
    let parent = match (args.parent, args.no_parent) {
        (Some(parent), _) => Some(parent),
        (None, false) => worker_from_env(),
        (None, true) => None,
    };
    let worker = synto.new_worker(NewWorkerRequest {
        handle: args.handle,
        agent: args.agent,
        repo: args.repo,
        branch: args.branch,
        base: args.base,
        prompt,
        title: args.title,
        project: args.project,
        parent,
        session: args
            .session
            .map_or(SessionChoice::Auto, SessionChoice::Named),
    })?;
    // stdout is just the handle, so callers can `t=$(synto new "...")`.
    println!("{}", worker.handle);
    eprintln!(
        "started {} (#{}, {}) in session {}, in {}",
        worker.name(),
        worker.id,
        worker.agent,
        worker.session,
        worker.dir
    );
    if args.jump {
        jump(synto, &worker.handle)?;
    }
    Ok(())
}

pub fn pr_add(synto: &Synto, worker: Option<String>, url: &str) -> anyhow::Result<()> {
    let Some(worker) = worker.or_else(worker_from_env) else {
        anyhow::bail!("which worker? pass --worker, or run this from inside a synto worker");
    };
    let (worker, pr) = synto.add_pr(&worker, url)?;
    println!("{} #{} {}", worker.handle, pr.number, pr.url);
    Ok(())
}

pub fn pr_ls(synto: &Synto, worker: Option<&str>) -> anyhow::Result<()> {
    let workers = synto.workers()?;
    let prs = match worker {
        Some(key) => synto.store.prs(synto.worker(key)?.id)?,
        None => synto.store.all_prs()?,
    };
    if prs.is_empty() {
        println!("no PRs recorded");
    }
    for pr in prs {
        let handle = workers
            .iter()
            .find(|t| t.id == pr.worker_id)
            .map_or("?", |t| t.handle.as_str());
        let state = pr.state.as_deref().unwrap_or("-").to_lowercase();
        println!(
            "{handle}  #{}  {state}  {}  {}",
            pr.number,
            pr.title.as_deref().unwrap_or(""),
            pr.url
        );
    }
    Ok(())
}

/// `synto attach`: the dashboard on an existing session.
pub fn attach(synto: &Synto, session: Option<String>) -> anyhow::Result<()> {
    let sessions = synto.sessions()?;
    let found = match &session {
        Some(name) => sessions.iter().find(|s| s.name == *name),
        None => sessions.first(),
    };
    let Some(found) = found else {
        let names: Vec<&str> = sessions.iter().map(|s| s.name.as_str()).collect();
        match session {
            Some(name) if !names.is_empty() => {
                bail!("no session `{name}`; sessions: {}", names.join(", "))
            }
            Some(name) => bail!("no session `{name}`; run `synto` to start one"),
            None => bail!("no sessions yet; run `synto` to start one"),
        }
    };
    crate::tui::launch(synto, Some(found.name.clone()), None)
}

pub fn ls(synto: &Synto, session: Option<&str>, json: bool) -> anyhow::Result<()> {
    let mut workers = synto.workers()?;
    if let Some(session) = session {
        workers.retain(|worker| worker.session == session);
    }
    if json {
        let all: Vec<_> = workers.iter().map(worker_json).collect();
        println!("{}", serde_json::to_string_pretty(&all)?);
        return Ok(());
    }
    if workers.is_empty() {
        println!("no workers; run `synto` and press n, or `synto new \"<what to do>\"`");
        return Ok(());
    }
    // Most recently active session first, like `synto attach` picks.
    let sessions = synto.store.sessions()?;
    let mut first = true;
    for info in &sessions {
        let members: Vec<_> = workers
            .iter()
            .filter(|worker| worker.session == info.name)
            .cloned()
            .collect();
        if members.is_empty() {
            continue;
        }
        if !first {
            println!();
        }
        first = false;
        println!(
            "session {} · {} worker{}, {} live",
            info.name,
            info.workers,
            if info.workers == 1 { "" } else { "s" },
            info.live
        );
        print_workers(&members);
    }
    Ok(())
}

fn print_workers(workers: &[synto_store::Worker]) {
    let rows: Vec<_> = tree(workers)
        .into_iter()
        .map(|(depth, worker)| {
            [
                worker.id.to_string(),
                format!(
                    "{}{} {}",
                    "  ".repeat(depth),
                    glyph(worker.status),
                    worker.handle
                ),
                worker.status.to_string(),
                worker.agent.clone(),
                age(worker.updated_at),
                worker.title.clone().unwrap_or_default(),
            ]
        })
        .collect();
    print_table(&["#", "WORKER", "STATUS", "AGENT", "AGE", "TITLE"], &rows);
}

pub fn show(synto: &Synto, key: &str, json: bool) -> anyhow::Result<()> {
    synto.reconcile()?;
    let worker = synto.worker(key)?;
    let transcript = worker.transcript_path.as_deref().map(Path::new);
    let subagents = transcript
        .map(|t| claude::TranscriptReader::default().subagents(t))
        .unwrap_or_default();
    let activity = transcript.map(claude::read_activity).unwrap_or_default();
    let events = synto.store.recent_events(worker.id, 15)?;
    if json {
        let mut value = worker_json(&worker);
        value["last_text"] = activity.last_text.into();
        value["last_tool"] = activity.last_tool.into();
        value["subagents"] = subagents
            .iter()
            .map(|s| {
                serde_json::json!({
                    "id": s.agent_id, "description": s.description, "type": s.agent_type,
                    "finished": s.finished, "updated_ms": s.updated_ms, "last_tool": s.last_tool,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }
    let field = |name: &str, value: Option<&str>| {
        if let Some(value) = value {
            println!("{name:>12}  {value}");
        }
    };
    field(
        "worker",
        Some(&format!("{} (#{})", worker.handle, worker.id)),
    );
    field("title", worker.title.as_deref());
    let status = match worker.exit_code {
        Some(code) if worker.status == Status::Exited => format!("exited ({code})"),
        _ => worker.status.to_string(),
    };
    field(
        "status",
        Some(&format!("{status}, {} ago", age(worker.updated_at))),
    );
    field("agent", Some(&worker.agent));
    field("project", worker.project.as_deref());
    let parent = worker
        .parent_id
        .and_then(|id| synto.store.get_worker(id).ok().flatten())
        .map(|p| p.handle);
    field("parent", parent.as_deref());
    field("dir", Some(&worker.dir));
    field("outputs", Some(&format!("{}/outputs", worker.worker_dir)));
    field("branch", worker.branch.as_deref());
    field("session", Some(&worker.session));
    field("conversation", worker.session_id.as_deref());
    field("last tool", activity.last_tool.as_deref());
    if !subagents.is_empty() {
        println!("\nsub-agents:");
        for agent in &subagents {
            println!(
                "  {} {}  [{}]  {} ago  {}",
                if agent.finished { "✓" } else { "⟳" },
                agent.description,
                agent.agent_type,
                age(agent.updated_ms),
                agent.last_tool.as_deref().unwrap_or_default()
            );
        }
    }
    if let Some(text) = &activity.last_text {
        println!("\nlast message:\n{text}");
    }
    if !events.is_empty() {
        println!("\nevents:");
        for event in events.iter().rev() {
            println!(
                "  {:>4} ago  {:<6} {:<14} {}",
                age(event.ts),
                event.source,
                event.kind,
                event.payload.as_deref().unwrap_or_default()
            );
        }
    }
    Ok(())
}

pub fn jump(synto: &Synto, key: &str) -> anyhow::Result<()> {
    let worker = synto.worker(key)?;
    synto.term(&worker)?.with_context(|| {
        format!(
            "worker `{}` has no open terminal; try `synto resume {}`",
            worker.handle, worker.handle
        )
    })?;
    crate::tui::launch(synto, Some(worker.session.clone()), Some(&worker.handle))
}

pub fn send(synto: &Synto, key: &str, message: &str) -> anyhow::Result<()> {
    Ok(synto.send(key, message)?)
}

pub fn rename(synto: &Synto, key: &str, title: &str) -> anyhow::Result<()> {
    let worker = synto.rename(key, Some(title))?;
    println!("{} {}", worker.handle, worker.name());
    Ok(())
}

pub fn stop(synto: &Synto, key: &str) -> anyhow::Result<()> {
    Ok(synto.stop(key)?)
}

pub fn resume(synto: &Synto, key: &str, then_jump: bool) -> anyhow::Result<()> {
    let worker = synto.resume(key)?;
    println!("{} {}", worker.handle, worker.status);
    if then_jump {
        jump(synto, key)?;
    }
    Ok(())
}

pub fn refresh(synto: &Synto, key: &str, now: bool) -> anyhow::Result<()> {
    let worker = synto.worker(key)?;
    if !now && worker.status.is_live() {
        eprintln!(
            "synto: refreshing `{}`: waiting for its turn to end, then for it to update its notes",
            worker.handle
        );
    }
    let worker = synto.refresh(key, RefreshOptions { now })?;
    println!("{} {}", worker.handle, worker.status);
    Ok(())
}

pub fn resume_lost(synto: &Synto) -> anyhow::Result<()> {
    let results = synto.resume_lost(None)?;
    if results.is_empty() {
        println!("no lost workers");
    }
    let mut failed = 0;
    for (handle, result) in results {
        match result {
            Ok(worker) => println!("{handle} {}", worker.status),
            Err(err) => {
                failed += 1;
                eprintln!("{handle}: {err}");
            }
        }
    }
    if failed > 0 {
        anyhow::bail!("{failed} worker(s) could not be resumed");
    }
    Ok(())
}

pub fn rm(synto: &Synto, key: &str, force: bool, delete_branch: bool) -> anyhow::Result<()> {
    Ok(synto.remove(
        key,
        RemoveOptions {
            force,
            delete_branch,
        },
    )?)
}

pub fn path(synto: &Synto, key: &str, outputs: bool) -> anyhow::Result<()> {
    let worker = synto.worker(key)?;
    if outputs {
        println!("{}/outputs", worker.worker_dir);
    } else {
        println!("{}", worker.dir);
    }
    Ok(())
}

/// A worker counts as stopped once it is neither starting nor running on two
/// consecutive polls, which skips the brief idle between a Claude session
/// starting and its first prompt being submitted.
pub fn wait(synto: &Synto, keys: &[String], timeout: Option<u64>) -> anyhow::Result<()> {
    let waiting: Vec<_> = keys
        .iter()
        .map(|key| synto.worker(key).map(|t| (t.id, t.handle)))
        .collect::<Result<_, _>>()?;
    let deadline = timeout.map(|secs| Instant::now() + Duration::from_secs(secs));
    let mut settled_once = false;
    loop {
        let workers = synto.workers()?;
        let find = |id: i64| workers.iter().find(|t| t.id == id);
        let settled = waiting.iter().all(|(id, _)| {
            find(*id).is_none_or(|t| !matches!(t.status, Status::Starting | Status::Running))
        });
        if settled && settled_once {
            for (id, handle) in &waiting {
                match find(*id) {
                    Some(worker) => println!("{} {}", worker.handle, worker.status),
                    None => println!("{handle} removed"),
                }
            }
            return Ok(());
        }
        settled_once = settled;
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            eprintln!("synto: timed out waiting");
            std::process::exit(2);
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

pub fn diff(synto: &Synto, key: &str) -> anyhow::Result<()> {
    print!("{}", synto.diff(key)?);
    Ok(())
}

pub fn agents(synto: &Synto) -> anyhow::Result<()> {
    for (name, agent) in &synto.config.agents {
        let marker = if *name == synto.config.default_agent {
            "*"
        } else {
            " "
        };
        let detail = match agent.kind {
            synto_core::config::AgentKind::Claude => format!("claude ({})", agent.command),
            synto_core::config::AgentKind::Generic => {
                format!("generic: {}", agent.start.as_deref().unwrap_or_default())
            }
        };
        println!("{marker} {name:<12} {detail}");
    }
    println!("\nconfig: {}", synto.home.config().display());
    Ok(())
}

fn print_table<const N: usize>(headers: &[&str; N], rows: &[[String; N]]) {
    let mut widths = headers.map(|h| h.chars().count());
    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let line = |cells: Vec<&str>| {
        let padded: Vec<String> = cells
            .iter()
            .zip(widths)
            .map(|(cell, width)| format!("{cell:<width$}"))
            .collect();
        println!("{}", padded.join("  ").trim_end());
    };
    line(headers.to_vec());
    for row in rows {
        line(row.iter().map(String::as_str).collect());
    }
}
