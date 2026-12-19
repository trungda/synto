//! Implementations of the scriptable subcommands.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use synto_core::ops::{RemoveOptions, TASK_ENV};
use synto_core::{NewTaskRequest, Synto, claude};
use synto_mux::Mux;
use synto_store::Status;

use crate::view::{age, glyph, task_json, tree};

#[derive(clap::Args)]
pub struct NewArgs {
    /// What the agent should do. Its first line becomes the task's title.
    #[arg(conflicts_with = "prompt_file")]
    prompt: Option<String>,
    /// Read the initial prompt from a file (`-` for stdin).
    #[arg(long)]
    prompt_file: Option<PathBuf>,
    /// Agent from config.toml (default: `default_agent`).
    #[arg(short, long)]
    agent: Option<String>,
    /// Create a git worktree of this repository for the task.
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
    /// Parent task (default: `$SYNTO_TASK`, i.e. the task running this).
    #[arg(long, conflicts_with = "no_parent")]
    parent: Option<String>,
    /// Don't attach to `$SYNTO_TASK` as parent.
    #[arg(long)]
    no_parent: bool,
    /// Jump to the new task's window.
    #[arg(long)]
    attach: bool,
}

pub fn new(synto: &Synto, args: NewArgs) -> anyhow::Result<()> {
    let prompt = match (&args.prompt, &args.prompt_file) {
        (Some(prompt), _) => Some(prompt.clone()),
        (None, Some(path)) => Some(crate::read_prompt_file(path)?),
        (None, None) => None,
    };
    let parent = match (args.parent, args.no_parent) {
        (Some(parent), _) => Some(parent),
        (None, false) => std::env::var(TASK_ENV).ok(),
        (None, true) => None,
    };
    let task = synto.new_task(NewTaskRequest {
        handle: args.handle,
        agent: args.agent,
        repo: args.repo,
        branch: args.branch,
        base: args.base,
        prompt,
        title: args.title,
        project: args.project,
        parent,
    })?;
    // stdout is just the handle, so callers can `t=$(synto new "...")`.
    println!("{}", task.handle);
    eprintln!(
        "started {} (#{}, {}) in {}",
        task.name(),
        task.id,
        task.agent,
        task.dir
    );
    if args.attach {
        attach(synto, &task.handle)?;
    }
    Ok(())
}

pub fn pr_add(synto: &Synto, task: Option<String>, url: &str) -> anyhow::Result<()> {
    let Some(task) = task.or_else(|| std::env::var(TASK_ENV).ok()) else {
        anyhow::bail!("which task? pass --task, or run this from inside a synto task");
    };
    let (task, pr) = synto.add_pr(&task, url)?;
    println!("{} #{} {}", task.handle, pr.number, pr.url);
    Ok(())
}

pub fn pr_ls(synto: &Synto, task: Option<&str>) -> anyhow::Result<()> {
    let tasks = synto.tasks()?;
    let prs = match task {
        Some(key) => synto.store.prs(synto.task(key)?.id)?,
        None => synto.store.all_prs()?,
    };
    if prs.is_empty() {
        println!("no PRs recorded");
    }
    for pr in prs {
        let handle = tasks
            .iter()
            .find(|t| t.id == pr.task_id)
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

pub fn ls(synto: &Synto, json: bool) -> anyhow::Result<()> {
    let tasks = synto.tasks()?;
    if json {
        let all: Vec<_> = tasks.iter().map(task_json).collect();
        println!("{}", serde_json::to_string_pretty(&all)?);
        return Ok(());
    }
    if tasks.is_empty() {
        println!("no tasks; run `synto` and press n, or `synto new \"<what to do>\"`");
        return Ok(());
    }
    let rows: Vec<_> = tree(&tasks)
        .into_iter()
        .map(|(depth, task)| {
            [
                task.id.to_string(),
                format!(
                    "{}{} {}",
                    "  ".repeat(depth),
                    glyph(task.status),
                    task.handle
                ),
                task.status.to_string(),
                task.agent.clone(),
                age(task.updated_at),
                task.title.clone().unwrap_or_default(),
            ]
        })
        .collect();
    print_table(&["#", "TASK", "STATUS", "AGENT", "AGE", "TITLE"], &rows);
    Ok(())
}

pub fn show(synto: &Synto, key: &str, json: bool) -> anyhow::Result<()> {
    synto.reconcile()?;
    let task = synto.task(key)?;
    let transcript = task.transcript_path.as_deref().map(Path::new);
    let subagents = transcript.map(claude::subagents).unwrap_or_default();
    let activity = transcript.map(claude::read_activity).unwrap_or_default();
    let events = synto.store.recent_events(task.id, 15)?;
    if json {
        let mut value = task_json(&task);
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
            println!("{name:>10}  {value}");
        }
    };
    field("task", Some(&format!("{} (#{})", task.handle, task.id)));
    field("title", task.title.as_deref());
    let status = match task.exit_code {
        Some(code) if task.status == Status::Exited => format!("exited ({code})"),
        _ => task.status.to_string(),
    };
    field(
        "status",
        Some(&format!("{status}, {} ago", age(task.updated_at))),
    );
    field("agent", Some(&task.agent));
    field("project", task.project.as_deref());
    let parent = task
        .parent_id
        .and_then(|id| synto.store.get_task(id).ok().flatten())
        .map(|p| p.handle);
    field("parent", parent.as_deref());
    field("dir", Some(&task.dir));
    field("outputs", Some(&format!("{}/outputs", task.task_dir)));
    field("branch", task.branch.as_deref());
    field("session", task.session_id.as_deref());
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

pub fn attach(synto: &Synto, key: &str) -> anyhow::Result<()> {
    let task = synto.task(key)?;
    let pane = synto.pane(&task)?.with_context(|| {
        format!(
            "task `{}` has no open pane; try `synto resume {}`",
            task.handle, task.handle
        )
    })?;
    if !synto.mux.switch_to(&pane)? {
        let status = synto.mux.attach_command().status()?;
        if !status.success() {
            bail!("tmux attach failed ({status})");
        }
    }
    Ok(())
}

pub fn send(synto: &Synto, key: &str, message: &str) -> anyhow::Result<()> {
    Ok(synto.send(key, message)?)
}

pub fn rename(synto: &Synto, key: &str, title: &str) -> anyhow::Result<()> {
    let task = synto.rename(key, Some(title))?;
    println!("{} {}", task.handle, task.name());
    Ok(())
}

pub fn stop(synto: &Synto, key: &str) -> anyhow::Result<()> {
    Ok(synto.stop(key)?)
}

pub fn resume(synto: &Synto, key: &str, then_attach: bool) -> anyhow::Result<()> {
    let task = synto.resume(key)?;
    println!("{} {}", task.handle, task.status);
    if then_attach {
        attach(synto, key)?;
    }
    Ok(())
}

pub fn resume_lost(synto: &Synto) -> anyhow::Result<()> {
    let results = synto.resume_lost()?;
    if results.is_empty() {
        println!("no lost tasks");
    }
    let mut failed = 0;
    for (handle, result) in results {
        match result {
            Ok(task) => println!("{handle} {}", task.status),
            Err(err) => {
                failed += 1;
                eprintln!("{handle}: {err}");
            }
        }
    }
    if failed > 0 {
        anyhow::bail!("{failed} task(s) could not be resumed");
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
    let task = synto.task(key)?;
    if outputs {
        println!("{}/outputs", task.task_dir);
    } else {
        println!("{}", task.dir);
    }
    Ok(())
}

/// A task counts as stopped once it is neither starting nor running on two
/// consecutive polls, which skips the brief idle between a Claude session
/// starting and its first prompt being submitted.
pub fn wait(synto: &Synto, keys: &[String], timeout: Option<u64>) -> anyhow::Result<()> {
    let waiting: Vec<_> = keys
        .iter()
        .map(|key| synto.task(key).map(|t| (t.id, t.handle)))
        .collect::<Result<_, _>>()?;
    let deadline = timeout.map(|secs| Instant::now() + Duration::from_secs(secs));
    let mut settled_once = false;
    loop {
        let tasks = synto.tasks()?;
        let find = |id: i64| tasks.iter().find(|t| t.id == id);
        let settled = waiting.iter().all(|(id, _)| {
            find(*id).is_none_or(|t| !matches!(t.status, Status::Starting | Status::Running))
        });
        if settled && settled_once {
            for (id, handle) in &waiting {
                match find(*id) {
                    Some(task) => println!("{} {}", task.handle, task.status),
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
