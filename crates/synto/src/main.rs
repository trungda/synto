//! `synto`: run and supervise many coding agents in tmux.
//!
//! `synto` with no arguments opens the dashboard, which is the whole user
//! interface. The subcommands are the same operations in scriptable form; the
//! main caller is agents themselves, delegating work to new tasks.

mod cli;
mod hook;
mod tui;
mod view;

use std::path::PathBuf;

use clap::{Parser, Subcommand};

/// Run and supervise many coding agents.
///
/// Run `synto` with no arguments to open the dashboard; everything can be done
/// from there. The subcommands below are for scripts and for agents delegating
/// work. TASK is a task's number (`12`) or handle (`survey-hnsw-12`).
#[derive(Parser)]
#[command(name = "synto", version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Start an agent on a new task; prints the task's handle.
    New(cli::NewArgs),
    /// Pull requests recorded for tasks.
    #[command(subcommand)]
    Pr(PrCommand),
    /// List tasks.
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// Show one task: details, sub-agents, recent events.
    Show {
        task: String,
        #[arg(long)]
        json: bool,
    },
    /// Jump to (or attach to) a task's tmux window.
    Attach { task: String },
    /// Type a message into a task's agent and press Enter.
    Send {
        task: String,
        #[arg(required = true, num_args = 1..)]
        message: Vec<String>,
    },
    /// Set a task's display name (no title resets it to the handle).
    Rename { task: String, title: Vec<String> },
    /// Kill a task's pane; its directory and worktree are kept.
    Stop { task: String },
    /// Reopen a stopped task's conversation in a new pane.
    Resume {
        #[arg(required_unless_present = "all")]
        task: Option<String>,
        /// Resume every task lost when tmux went away (crash, reboot); tasks
        /// you stopped stay stopped.
        #[arg(long, conflicts_with_all = ["task", "attach"])]
        all: bool,
        /// Jump to the task's window afterwards.
        #[arg(long)]
        attach: bool,
    },
    /// Delete a task: pane, worktree, task directory and history.
    Rm {
        task: String,
        /// Delete even if running or the worktree has uncommitted changes.
        #[arg(long)]
        force: bool,
        /// Also delete the task's git branch.
        #[arg(long)]
        delete_branch: bool,
    },
    /// Print a task's working directory (or its outputs directory).
    Path {
        task: String,
        #[arg(long)]
        outputs: bool,
    },
    /// Block until every given task stops working (idle, waiting or exited).
    Wait {
        #[arg(required = true, num_args = 1..)]
        tasks: Vec<String>,
        /// Give up after this many seconds (exit code 2).
        #[arg(long)]
        timeout: Option<u64>,
    },
    /// Show changes in a task's worktree since it was created.
    Diff { task: String },
    /// List configured agents.
    Agents,
    /// Run the dashboard in this terminal (no tmux session setup).
    #[command(hide = true)]
    Tui,
    /// Called by agent hooks; not for direct use.
    #[command(hide = true)]
    Hook {
        event: String,
        #[arg(long)]
        code: Option<i64>,
        /// Task id or handle; defaults to `$SYNTO_TASK`.
        #[arg(long)]
        task: Option<String>,
        /// synto home; defaults to `$SYNTO_HOME`, else `~/.synto`.
        #[arg(long)]
        home: Option<std::path::PathBuf>,
    },
}

#[derive(Subcommand)]
enum PrCommand {
    /// Record a PR for a task (default: `$SYNTO_TASK`, the task running this).
    Add {
        url: String,
        #[arg(long)]
        task: Option<String>,
    },
    /// List recorded PRs, of one task or all.
    Ls { task: Option<String> },
}

fn main() {
    let cli = Cli::parse();
    // Hooks must never fail loudly or print anything: agents may treat hook
    // output or a non-zero exit as feedback.
    if let Some(Command::Hook {
        event,
        code,
        task,
        home,
    }) = cli.command
    {
        hook::run(&event, code, task, home);
        return;
    }
    if let Err(err) = synto_mux::Tmux::check_installed() {
        eprintln!("{err}");
        std::process::exit(1);
    }
    if let Err(err) = run(cli) {
        eprintln!("synto: {err:#}");
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> anyhow::Result<()> {
    let synto = synto_core::Synto::open()?;
    let Some(command) = cli.command else {
        return tui::launch(&synto);
    };
    match command {
        Command::New(args) => cli::new(&synto, args),
        Command::Pr(PrCommand::Add { url, task }) => cli::pr_add(&synto, task, &url),
        Command::Pr(PrCommand::Ls { task }) => cli::pr_ls(&synto, task.as_deref()),
        Command::Ls { json } => cli::ls(&synto, json),
        Command::Show { task, json } => cli::show(&synto, &task, json),
        Command::Attach { task } => cli::attach(&synto, &task),
        Command::Send { task, message } => cli::send(&synto, &task, &message.join(" ")),
        Command::Rename { task, title } => cli::rename(&synto, &task, &title.join(" ")),
        Command::Stop { task } => cli::stop(&synto, &task),
        Command::Resume { task, all, attach } => match task {
            Some(task) if !all => cli::resume(&synto, &task, attach),
            _ => cli::resume_lost(&synto),
        },
        Command::Rm {
            task,
            force,
            delete_branch,
        } => cli::rm(&synto, &task, force, delete_branch),
        Command::Path { task, outputs } => cli::path(&synto, &task, outputs),
        Command::Wait { tasks, timeout } => cli::wait(&synto, &tasks, timeout),
        Command::Diff { task } => cli::diff(&synto, &task),
        Command::Agents => cli::agents(&synto),
        Command::Tui => tui::run(&synto),
        Command::Hook { .. } => unreachable!("handled before opening synto"),
    }
}

/// Reads `--prompt-file`, `-` meaning stdin.
fn read_prompt_file(path: &PathBuf) -> anyhow::Result<String> {
    use std::io::Read;

    if path.as_os_str() == "-" {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text)?;
        return Ok(text);
    }
    Ok(std::fs::read_to_string(path)?)
}
