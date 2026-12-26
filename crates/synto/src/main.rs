//! `synto`: run and supervise many coding agents in tmux.
//!
//! `synto` with no arguments opens the dashboard, which is the whole user
//! interface. The subcommands are the same operations in scriptable form; the
//! main caller is agents themselves, delegating work to new workers.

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
/// work. WORKER is a worker's number (`12`) or handle (`survey-hnsw-12`).
#[derive(Parser)]
#[command(name = "synto", version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Start an agent on a new worker; prints the worker's handle.
    New(cli::NewArgs),
    /// Pull requests recorded for workers.
    #[command(subcommand)]
    Pr(PrCommand),
    /// List workers.
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// Show one worker: details, sub-agents, recent events.
    Show {
        worker: String,
        #[arg(long)]
        json: bool,
    },
    /// Jump to (or attach to) a worker's tmux window.
    Attach { worker: String },
    /// Type a message into a worker's agent and press Enter.
    Send {
        worker: String,
        #[arg(required = true, num_args = 1..)]
        message: Vec<String>,
    },
    /// Set a worker's display name (no title resets it to the handle).
    Rename { worker: String, title: Vec<String> },
    /// Kill a worker's pane; its directory and worktree are kept.
    Stop { worker: String },
    /// Reopen a stopped worker's conversation in a new pane.
    Resume {
        #[arg(required_unless_present = "all")]
        worker: Option<String>,
        /// Resume every worker lost when tmux went away (crash, reboot); workers
        /// you stopped stay stopped.
        #[arg(long, conflicts_with_all = ["worker", "attach"])]
        all: bool,
        /// Jump to the worker's window afterwards.
        #[arg(long)]
        attach: bool,
    },
    /// Continue a Claude worker in a fresh conversation primed with its notes.
    /// A live worker first finishes its turn and updates its notes.
    Refresh {
        worker: String,
        /// Restart right away, without asking the worker to update its notes.
        #[arg(long)]
        now: bool,
    },
    /// Delete a worker: pane, worktree, worker directory and history.
    Rm {
        worker: String,
        /// Delete even if running or the worktree has uncommitted changes.
        #[arg(long)]
        force: bool,
        /// Also delete the worker's git branch.
        #[arg(long)]
        delete_branch: bool,
    },
    /// Print a worker's working directory (or its outputs directory).
    Path {
        worker: String,
        #[arg(long)]
        outputs: bool,
    },
    /// Block until every given worker stops working (idle, waiting or exited).
    Wait {
        #[arg(required = true, num_args = 1..)]
        workers: Vec<String>,
        /// Give up after this many seconds (exit code 2).
        #[arg(long)]
        timeout: Option<u64>,
    },
    /// Show changes in a worker's worktree since it was created.
    Diff { worker: String },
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
        /// Worker id or handle; defaults to `$SYNTO_WORKER`. `--task` is
        /// what hook settings written before the rename pass.
        #[arg(long, alias = "task")]
        worker: Option<String>,
        /// synto home; defaults to `$SYNTO_HOME`, else `~/.synto`.
        #[arg(long)]
        home: Option<std::path::PathBuf>,
    },
}

#[derive(Subcommand)]
enum PrCommand {
    /// Record a PR for a worker (default: `$SYNTO_WORKER`, the worker running this).
    Add {
        url: String,
        #[arg(long, alias = "task")]
        worker: Option<String>,
    },
    /// List recorded PRs, of one worker or all.
    Ls { worker: Option<String> },
}

fn main() {
    let cli = Cli::parse();
    // Hooks must never fail loudly or print anything: agents may treat hook
    // output or a non-zero exit as feedback.
    if let Some(Command::Hook {
        event,
        code,
        worker,
        home,
    }) = cli.command
    {
        hook::run(&event, code, worker, home);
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
        Command::Pr(PrCommand::Add { url, worker }) => cli::pr_add(&synto, worker, &url),
        Command::Pr(PrCommand::Ls { worker }) => cli::pr_ls(&synto, worker.as_deref()),
        Command::Ls { json } => cli::ls(&synto, json),
        Command::Show { worker, json } => cli::show(&synto, &worker, json),
        Command::Attach { worker } => cli::attach(&synto, &worker),
        Command::Send { worker, message } => cli::send(&synto, &worker, &message.join(" ")),
        Command::Rename { worker, title } => cli::rename(&synto, &worker, &title.join(" ")),
        Command::Stop { worker } => cli::stop(&synto, &worker),
        Command::Resume {
            worker,
            all,
            attach,
        } => match worker {
            Some(worker) if !all => cli::resume(&synto, &worker, attach),
            _ => cli::resume_lost(&synto),
        },
        Command::Refresh { worker, now } => cli::refresh(&synto, &worker, now),
        Command::Rm {
            worker,
            force,
            delete_branch,
        } => cli::rm(&synto, &worker, force, delete_branch),
        Command::Path { worker, outputs } => cli::path(&synto, &worker, outputs),
        Command::Wait { workers, timeout } => cli::wait(&synto, &workers, timeout),
        Command::Diff { worker } => cli::diff(&synto, &worker),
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
