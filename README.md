# synto

**A fast terminal supervisor for running many coding agents at once.** Each worker is one agent
in its own git worktree (or scratch dir), in its own tmux window. synto shows them all live,
tells you which ones need you, and gets out of the way. Claude Code is first-class today; more
agents are next on the [roadmap](#roadmap).

<!-- Demo GIF goes here: docs/demo.gif -->

- **Agents can delegate to agents.** A worker can start child workers (`synto new`), wait on
  them (`synto wait`) and read their outputs, and you watch the whole tree.
- **Nothing is lost on a crash or reboot.** Workers, worktrees and Claude conversations are on
  disk; `R` resumes every lost worker, each in its own conversation.
- **Long-lived workers stay sharp.** Keep a worker for weeks: it keeps notes, synto flags a
  conversation that has grown heavy, and `r` continues it in a fresh one primed with those notes.
- **Live, and fast.** Claude Code hooks report status as it happens (a worker waiting on you
  shows within ~50 ms); each worker's uncommitted files, commits and PRs are on the dashboard.
- **You stay in the terminal, and you don't need to know tmux.** `s` drops you into a shell
  in a worker's worktree, and the key back is always on screen.

| agent                                         | live status | exact resume       | delegation |
| --------------------------------------------- | ----------- | ------------------ | ---------- |
| [Claude Code](https://claude.com/claude-code) | ✓ (hooks)   | ✓                  | ✓          |
| any other terminal agent (Codex, opencode, …) | until exit  | its resume command | –          |

### Why not Claude Code's sub-agents, or Claude Squad?

Sub-agents share one directory, can't be watched or steered while they run, and end with their
session. synto workers each get a worktree and a window you can jump into, survive reboots, and
can run for weeks. Claude Squad and similar tools run agents side by side in tmux; synto adds
agents that start and wait on other agents, and long-lived workers that refresh themselves from
their notes.

## Install

```bash
brew install tmux     # or apt install tmux; synto needs tmux 3.2+
cargo install synto   # or a prebuilt binary from GitHub Releases
```

From source: `cargo install --locked --git https://github.com/trungda/synto synto`.

The name is from the Greek _syntonistís_ (συντονιστής), "coordinator".

## Use

```bash
synto           # a new, empty session
synto attach    # (or `synto a`) back to the last session you used
```

That's it. Press `n`, type what the agent should do, press `enter`. synto names the worker from
your prompt, gives it a git worktree of the repo you launched from (or a scratch dir if you
clear the repo field), and starts the agent. `enter` on a worker jumps into its window, and
`F12` brings the dashboard back (`back_key` in the config; it only acts inside synto, so `F12`
keeps working as usual in your other tmux sessions).

Like tmux, synto groups workers in **sessions**. `synto` always opens a dashboard on a new, empty
session; its first worker brings it into being, named `0`, `1`, ... Quitting the dashboard or
closing the terminal leaves the agents running, and `synto attach [NAME]` reopens the session
(the most recently active one without a name). An empty dashboard lists the earlier sessions,
and `synto ls` shows every session's workers. A session ends with its last worker.

Each `synto` is a tmux session of its own: the dashboard is its first window, and the session's
workers are windows next to it (`Ctrl-b n` / `Ctrl-b p` cycle through them). From a plain
terminal `synto` attaches to it; inside tmux it switches your client there. `q` closes the
dashboard (and, from inside tmux, takes you back to your session); so does detaching with
`Ctrl-b d` from a plain terminal. Several terminals can show different sessions, or the same one,
and jumping to a worker in one never moves another.

| key     | action                                                                  |
| ------- | ----------------------------------------------------------------------- |
| `n`     | new worker: prompt (required), agent and repo (pre-filled)              |
| `enter` | jump to the worker's window (the footer shows the key back)             |
| `s`     | shell in the repo the agent last worked in, next to the agent's window  |
| `o`     | open the repo the agent last worked in, in your editor (see below)      |
| `m`     | type a message into the agent (paste and multi-line work)               |
| `e`     | rename the worker (display name only)                                   |
| `r`     | refresh a live worker (see below); resume a stopped one                 |
| `R`     | resume the session's workers lost when tmux went away (crash, reboot)   |
| `x`     | stop: kill the agent, keep dir / worktree / history                     |
| `d`     | diff of the worker's worktree since it started                          |
| `D`     | remove: window, worktree, worker dir, history (`F` forces; branch kept) |
| `a`     | show / hide stopped workers                                             |
| `PgUp`  | scroll the screen pane back (`PgDn`, `Ctrl-u`/`Ctrl-d`, mouse wheel)    |
| `j` `k` | move · `g` `G` top / bottom · `?` help · `q` quit (agents keep running) |

You don't need to know tmux: inside a worker's window, the tmux status line shows how many
workers need you and the key back to the dashboard (turn it off with `status_line = false` in the
config; it only changes the dashboards' sessions, never your own).

Status: `●` running · `◉` waiting for you · `○` idle · `◌` starting · `✓` exited · `✗` killed.
`±N` after a worker means N files in its worktree have uncommitted changes; the detail pane's
`changes` line adds everything since the worker started (files, `+`/`−` lines, commits) and
whether its branch is pushed.
Claude workers report status through hooks. If a wrapper keeps the hooks from running, synto
falls back to the session transcript (running vs idle; a permission prompt shows as running).

The header's `Σ` line sums token usage over every Claude worker, finished ones included (read
from Claude's transcripts; input counts every call's full context, so most of it is cache reads).
The detail pane shows the selected worker's share.

To poke at a worktree yourself (`git status`, `git diff`, `git commit`, tests), press `s`: a
shell opens in a tmux window next to the agent's (`sh/<handle>`), in the repo the agent last worked
in. The key back is the same as from any worker; `s` again returns to the same shell.

Agents don't always stay in their worktree: Claude can `cd` into other checkouts. The detail
pane's `repos` lists every git repository the agent worked in (from its transcript), most recent
first, and `o` opens the latest one. Pick the editor in `~/.synto/config.toml`:

```toml
[editor]
command = "nvim" # default: $VISUAL, then $EDITOR, then `code`
terminal = true # true: tmux window next to the agent; false: GUI app in the background
```

`terminal` is guessed when unset (`code`, `cursor`, `zed`, `subl`, JetBrains IDEs are GUI).

Close the terminal whenever you like: agents keep running in tmux, and `synto` brings the
dashboard back.

Use workers however suits the work. Keep one for weeks, like a teammate you check in with and
hand new problems to (a long research thread, say), or start one for a single job and remove it
(`D`) when the job is done.

### Long-lived workers: notes and refresh

A conversation that runs for days grows heavy: Claude compacts it (losing detail) and answers
get worse. Each Claude worker keeps running notes in `~/.synto/workers/<handle>/notes.md`
(`$SYNTO_NOTES`): findings, decisions and why, open questions, next steps. It may edit that file
without a permission prompt.

The worker list flags a heavy conversation with `⚠`: its context passed `warn_tokens`, or Claude
compacted it. The detail pane's `context` line shows the size. `r` on a live Claude worker
refreshes it:

1. it finishes its current turn;
2. synto asks it to bring its notes up to date, and waits for that turn to end;
3. synto restarts it in a new conversation (same name, directory and branch) whose first prompt
   points at the notes, the original request and the old transcript, which it can search for
   details.

`synto refresh WORKER` does the same from a script (it blocks until done; `--now` skips the
notes update). Token totals and PRs still include the conversations a worker was refreshed from.
To refresh automatically between turns, turn on `auto`:

```toml
[refresh]
warn_tokens = 150000 # flag workers past this context size
auto = false # true: refresh once a turn ends past auto_tokens
auto_tokens = 200000
```

Auto-refresh runs from the worker's own hooks, so it works with the dashboard closed.

### Pull requests

PRs an agent opens are recorded with its worker: `gh pr create` output and Claude's own git
tagging in the transcript, plus PRs for branches the agent pushed (`gh pr list --head`). The
detail pane lists them with title, state and checks (refreshed in the background every minute)
and the full URL, so your terminal can open it (Cmd-click in iTerm). `synto pr ls [WORKER]` lists
them; `synto pr add URL` records one opened some other way.

### After a crash or reboot

Workers, worktrees, outputs and Claude conversations are all on disk (`~/.synto/synto.db`,
`~/.synto/workers/`, the worktrees, Claude's transcripts); only the running processes are lost.
Run `synto attach`: workers whose panes vanished show `✗ killed`, and `R` restarts the session's
(`synto resume --all`: every session's), continuing each Claude conversation. Workers you stopped with `x` stay stopped.

## Architecture

```
you ── terminal app (iTerm, Ghostty) ── renders text, sends keys
               │
┌──────────────▼─────────────────────────────────────────────────────┐
│ tmux server: keeps every program alive in the background,          │
│ one PTY per window                                                 │
│                                                                    │
│  session synto                                                     │
│  window 0  survey-hnsw-1 ──────► claude   cwd: scratch dir         │
│  window 1  rdb-tables-2 ───────► codex    cwd: git worktree        │
│  sessions synto-dash-<pid>: one per dashboard, workers linked in   │
└──────────────▲──────────────────────────────────┬──────────────────┘
               │ tmux commands: new-window,       │ agents report status:
               │ capture-pane, send-keys,         │ Claude hooks / exit code
               │ list-panes, kill-window          │ → `synto hook <event>`
┌──────────────┴──────────────────────────────────▼──────────────────┐
│ synto (binary)        dashboard (ratatui), CLI, hook entry point   │
│   │                                                                │
│   ▼                                                                │
│ synto-core            workers: create / stop / resume / remove,    │
│   │   │               agent command lines, Claude hooks and        │
│   │   │               transcripts, git worktrees, config           │
│   │   ▼                                                            │
│   │ synto-mux         Mux trait + Tmux backend (runs `tmux`)       │
│   ▼                                                                │
│ synto-store           SQLite: workers + event log                  │
└──────────────────────────────────┬─────────────────────────────────┘
                                   ▼
         ~/.synto/synto.db          workers, statuses, events (SQLite, WAL)
         ~/.synto/workers/<handle>/ prompt, notes, outputs/, agent settings, work/
         ~/.synto/worktrees/        one git worktree per worker
         ~/.synto/config.toml       agents, limits, refresh
```

- **tmux** is the engine: its server owns each agent's terminal (a PTY), so agents keep running
  when you close the dashboard or your terminal app, and synto can read their screens and type
  into them.
- **Dashboards**: nobody attaches to `synto` itself. Each dashboard gets its own tmux session,
  runs in its first window, and links its session's worker windows into it (a tmux window can be
  in several sessions at once). Terminals don't drag each other around, and closing a dashboard
  only unlinks the workers' windows.
- **synto** never sits between you and an agent. `synto-core` tells tmux what to do through
  `synto-mux`, and records status in SQLite through `synto-store`.
- **The dashboard never waits on I/O.** A background loader thread does all the tmux, git,
  transcript and SQLite work and sends the UI only what changed; the UI thread just draws (about
  1 ms a frame). See [Performance](#performance).
- **Status.** Every worker's window runs `<agent>; synto hook exit --code $?`, so any agent's exit
  is recorded. Claude workers also report through hooks installed per launch with
  `claude --settings ~/.synto/workers/<handle>/claude-settings.json` (your global Claude settings
  are untouched): prompt submitted → running, permission prompt → waiting, turn done → idle.
  Other agents show running until they exit; the dashboard shows when their screen last changed.
- **Workers** have a number (`12`, internal), a handle generated from the prompt
  (`survey-hnsw-12`, used for directories, branches and tmux windows; never changes) and an
  editable title (defaults to the prompt's first line).
- **Resume.** Claude workers start with `--session-id <uuid>` and resume with `--resume <uuid>`.
  Other agents run their configured `resume` command in the worker's own directory.
- **Sub-agents.** For Claude workers the detail pane lists sub-agents from the session's transcript
  directory (`<session>/subagents/*.meta.json`). That layout is Claude Code internal and parsed
  leniently.
- **Handoff between agents** goes through files: each worker writes deliverables to its
  `outputs/` directory.

## Performance

The dashboard is built to stay instant with dozens of workers and long transcripts:

- **Status in ~20–50 ms.** Hooks write to SQLite; the loader polls SQLite's `data_version` every
  20 ms (a microsecond query that changes only when another process commits), so a status change
  shows almost as soon as the hook fires.
- **Live screen.** The selected worker's screen is captured 4× a second while the dashboard is on
  screen, and once a second while you are in another window.
- **Work only on change.** One `tmux list-panes` a second catches panes that died without a hook.
  Transcripts are read incrementally and only when they grow; activity and sub-agents are cached
  by file size and mtime; PRs are written only when a new one appears.
- **Instant start.** The first frame is drawn from SQLite in about 1 ms. Transcripts are then
  read in 4 MB chunks within a 30 ms budget per cycle (the selected worker first), so a cold
  start over hundreds of MB never holds up status updates.

Measured with `scripts/perf.sh` (40 Claude workers, 5 MB transcripts each):

|                              | before     | now      |
| ---------------------------- | ---------- | -------- |
| hook → dashboard             | 500–750 ms | 20–50 ms |
| UI thread blocked per second | ~34 ms     | 0        |
| first frame                  | ~280 ms    | ~1 ms    |
| CPU, dashboard on screen     | 3.5%       | 4.0%     |
| CPU, dashboard hidden        | 3.5%       | 2.3%     |

## Configuration

`~/.synto/config.toml` is created on first run, with comments. Agents:

```toml
[agents.claude]
kind = "claude" # hooks, exact resume, sub-agents
command = "claude"
args = ["--model", "opus"]
session_id = true # pass --session-id / --resume
system_prompt = true # --append-system-prompt with synto instructions

[agents.codex]
kind = "generic" # any terminal program
start = "codex {prompt}" # {prompt} {id} {worker_dir} {outputs}
resume = "codex resume --last"
```

`codex` and `opencode` in the default config are experimental and untested so far; check each tool's
`--help`.

## Agent and scripting API

You don't need these; the dashboard does everything. They exist so agents can delegate work to
new workers you can watch, and for scripts. WORKER is a worker's number or handle.

```
synto new [PROMPT] [--prompt-file F] [-a AGENT] [-r REPO] [--branch B] [--base REF]
          [--title T] [--handle H] [--project P] [--parent WORKER | --no-parent]
          [--session NAME] [--jump]
                                  # prints the new worker's handle
synto attach [SESSION]              (alias `a`; the dashboard on an earlier session)
synto ls [--session S] [--json]     synto show WORKER [--json]
synto jump WORKER                   synto send WORKER MESSAGE...
synto rename WORKER [TITLE...]      synto stop WORKER
synto resume WORKER [--jump]        synto rm WORKER [--force] [--delete-branch]
synto resume --all                  (after a crash: every worker whose pane vanished)
synto refresh WORKER [--now]        (fresh conversation primed with the worker's notes)
synto pr ls [WORKER]                synto pr add URL [--worker WORKER]
synto path WORKER [--outputs]       synto wait WORKER... [--timeout SECS]
synto diff WORKER                   synto agents
```

`synto new` run from inside a worker (where `$SYNTO_WORKER` is set) makes the new worker its child,
in the parent's session, so an orchestrating agent can fan work out, `synto wait` for it, and read
`$(synto path <child> --outputs)`. `[limits]` in the config caps depth, children and total
running workers. Claude workers are told about these commands through their appended system prompt. From a plain shell, `synto new`
joins the most recently active session unless given `--session`.

## Known gaps

- A new directory may show Claude's "trust this folder" prompt: the worker stays `starting` and
  the dashboard says so; answer it in the worker's window.
- Two workers running dev servers can collide on ports; synto doesn't isolate them yet.

## Roadmap

synto is an agent runtime: its basic unit is the agent (identity, lifecycle, state,
relationships, events), and a terminal is one way to look at it. tmux is the first backend, not a
dependency: only `synto-mux/src/tmux.rs` knows about it, and everything else goes through the
`Mux` trait.

1. **Runtime core**, the same on every backend:
   - `synto done`: a worker says it has finished and hands back a result, instead of synto
     guessing from an idle prompt.
   - Budgets (tokens, time) per worker and per tree of workers.
   - Restart policies, so a supervisor can bring a crashed worker back.
   - `synto wait --any`, to act on whichever child finishes first.
   - Agent specs: a file that describes a worker (agent, prompt, limits) so it can be started
     again or shared.
2. **Headless agents** (`claude -p`, SDK agents, scripts) through a process backend: no terminal,
   output to a log, the same worker tree and status. Each worker picks its backend.
3. **A live terminal inside the dashboard** (via tmux control mode): watch and type into a worker
   without leaving the list.
4. **A PTY backend** where synto holds each agent's terminal itself (one small process per
   worker), when replay, status for any agent from terminal signals, remote clients or Windows
   need it. Other hosts can plug in the same way, e.g. [Rex](https://flaviocopes.com/rex/) once
   its CLI is stable.

Alongside:

- **More agents, first-class:** Codex, Gemini CLI, opencode. Each needs a live status signal
  (hooks where the agent has them), exact resume, and synto's delegation instructions; the core
  is agent-agnostic already.
- **Land a worker's work** from the dashboard: review, merge or open a PR, then clean up.
- **Take over from another device:** connect to a machine running synto from any laptop or a
  phone.
- **Notifications** when a worker needs you.
- **Port and environment isolation** between workers.
- Recipes (design → approve → implement → review; research fan-out and synthesis), sub-agent
  rows in the worker tree with a transcript viewer, a project knowledge base.

## Development

```bash
make build    make test    make lint    make fmt
./scripts/smoke.sh   # end-to-end against a private tmux server
./scripts/perf.sh [WORKERS] [MB] [SECONDS]   # dashboard latency, CPU and per-phase timings
```

`SYNTO_TRACE=1` makes the dashboard append per-phase timings (loader cycles, draws, startup) to
`$SYNTO_HOME/trace.log`; `perf.sh` summarizes them. `cargo run --release -p synto-core --example
transcript_perf [MB] [SUBAGENTS]` times transcript parsing alone.
