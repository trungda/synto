# synto

Run and supervise many coding agents at once. Each task is one agent (Claude Code, Codex,
opencode, or any terminal program) working in its own directory, either a git worktree or a
scratch dir. `synto` gives you one dashboard over all of them.

The name is from the Greek _syntonistís_ (συντονιστής), "coordinator".

## Use

```bash
synto
```

That's it. Press `n`, type what the agent should do, press `enter`. synto names the task from
your prompt, gives it a git worktree of the repo you launched from (or a scratch dir if you
clear the repo field), and starts the agent. `enter` on a task jumps into it; `Ctrl-b 0` comes
back to the dashboard.

| key     | action                                                                  |
| ------- | ----------------------------------------------------------------------- |
| `n`     | new task: prompt (required), agent and repo (pre-filled)                |
| `enter` | jump to the task's window (`Ctrl-b 0` returns)                          |
| `o`     | open the repo the agent last worked in, in your editor (see below)      |
| `m`     | type a message into the agent (paste and multi-line work)               |
| `e`     | rename the task (display name only)                                     |
| `r`     | resume a stopped task's conversation                                    |
| `R`     | resume every task lost when tmux went away (crash, reboot)              |
| `x`     | stop: kill the agent, keep dir / worktree / history                     |
| `d`     | diff of the task's worktree since it started                            |
| `D`     | remove: window, worktree, task dir, history (`F` forces; branch kept)   |
| `a`     | show / hide finished tasks                                              |
| `PgUp`  | scroll the screen pane back (`PgDn`, `Ctrl-u`/`Ctrl-d`, mouse wheel)    |
| `j` `k` | move · `g` `G` top / bottom · `?` help · `q` quit (agents keep running) |

Status: `●` running · `◉` waiting for you · `○` idle · `◌` starting · `✓` exited · `✗` killed.
Claude tasks report status through hooks. If a wrapper keeps the hooks from running, synto
falls back to the session transcript (running vs idle; a permission prompt shows as running).

The header's `Σ` line sums token usage over every Claude task, finished ones included (read
from Claude's transcripts; input counts every call's full context, so most of it is cache reads).
The detail pane shows the selected task's share.

Agents don't always stay in their worktree: Claude can `cd` into other checkouts. The detail
pane's `repos` lists every git repository the agent worked in (from its transcript), most recent
first, and `o` opens the latest one. Pick the editor in `~/.synto/config.toml`:

```toml
[editor]
command = "nvim" # default: $VISUAL, then $EDITOR, then `code`
terminal = true # true: tmux window next to the agent; false: GUI app in the background
```

`terminal` is guessed when unset (`code`, `cursor`, `zed`, `subl`, JetBrains IDEs are GUI).

### Pull requests

PRs an agent opens are recorded with its task: `gh pr create` output and Claude's own git
tagging in the transcript, plus PRs for branches the agent pushed (`gh pr list --head`). The
detail pane lists them with title, state and checks (refreshed in the background every minute)
and the full URL, so your terminal can open it (Cmd-click in iTerm). `synto pr ls [TASK]` lists
them; `synto pr add URL` records one opened some other way.

### After a crash or reboot

Tasks, worktrees, outputs and Claude conversations are all on disk (`~/.synto/synto.db`,
`~/.synto/tasks/`, the worktrees, Claude's transcripts); only the running processes are lost.
Run `synto`: tasks whose panes vanished show `✗ killed`, and `R` (or `synto resume --all`)
restarts them all, continuing each Claude conversation. Tasks you stopped with `x` stay stopped.

## Install

```bash
brew install tmux       # synto needs tmux 3.2+; it tells you if it's missing
make install            # cargo install --locked --path crates/synto  ->  ~/.cargo/bin/synto
```

## Architecture

```
you ── terminal app (iTerm, Ghostty) ── renders text, sends keys
               │
┌──────────────▼─────────────────────────────────────────────────────┐
│ tmux server: keeps every program alive in the background,          │
│ one PTY per window                                                 │
│                                                                    │
│  window 0  dash ───────────────► synto dashboard (TUI)             │
│  window 1  survey-hnsw-1 ──────► claude   cwd: scratch dir         │
│  window 2  rdb-tables-2 ───────► codex    cwd: git worktree        │
└──────────────▲──────────────────────────────────┬──────────────────┘
               │ tmux commands: new-window,       │ agents report status:
               │ capture-pane, send-keys,         │ Claude hooks / exit code
               │ list-panes, kill-window          │ → `synto hook <event>`
┌──────────────┴──────────────────────────────────▼──────────────────┐
│ synto (binary)        dashboard (ratatui), CLI, hook entry point   │
│   │                                                                │
│   ▼                                                                │
│ synto-core            tasks: create / stop / resume / remove,      │
│   │   │               agent command lines, Claude hooks and        │
│   │   │               transcripts, git worktrees, config           │
│   │   ▼                                                            │
│   │ synto-mux         Mux trait + Tmux backend (runs `tmux`)       │
│   ▼                                                                │
│ synto-store           SQLite: tasks + event log                    │
└──────────────────────────────────┬─────────────────────────────────┘
                                   ▼
         ~/.synto/synto.db        tasks, statuses, events (SQLite, WAL)
         ~/.synto/tasks/<handle>/ prompt, outputs/, agent settings, work/
         ~/.synto/worktrees/      one git worktree per task
         ~/.synto/config.toml     agents and limits
```

- **tmux** is the engine: its server owns each agent's terminal (a PTY), so agents keep running
  when you close the dashboard or your terminal app, and synto can read their screens and type
  into them.
- **synto** never sits between you and an agent. `synto-core` tells tmux what to do through
  `synto-mux`, and records status in SQLite through `synto-store`.
- **Status.** Every task's window runs `<agent>; synto hook exit --code $?`, so any agent's exit
  is recorded. Claude tasks also report through hooks installed per launch with
  `claude --settings ~/.synto/tasks/<handle>/claude-settings.json` (your global Claude settings
  are untouched): prompt submitted → running, permission prompt → waiting, turn done → idle.
  Other agents show running until they exit; the dashboard shows when their screen last changed.
- **Tasks** have a number (`12`, internal), a handle generated from the prompt
  (`survey-hnsw-12`, used for directories, branches and tmux windows; never changes) and an
  editable title (defaults to the prompt's first line).
- **Resume.** Claude tasks start with `--session-id <uuid>` and resume with `--resume <uuid>`.
  Other agents run their configured `resume` command in the task's own directory.
- **Sub-agents.** For Claude tasks the detail pane lists sub-agents from the session's transcript
  directory (`<session>/subagents/*.meta.json`). That layout is Claude Code internal and parsed
  leniently.
- **Handoff between agents** goes through files: each task writes deliverables to its
  `outputs/` directory.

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
start = "codex {prompt}" # {prompt} {id} {task_dir} {outputs}
resume = "codex resume --last"
```

The flags for `codex` and `opencode` in the default config are unverified; check each tool's
`--help`.

## Agent and scripting API

You don't need these; the dashboard does everything. They exist so agents can delegate work to
new tasks you can watch, and for scripts. TASK is a task's number or handle.

```
synto new [PROMPT] [--prompt-file F] [-a AGENT] [-r REPO] [--branch B] [--base REF]
          [--title T] [--handle H] [--project P] [--parent TASK | --no-parent] [--attach]
                                  # prints the new task's handle
synto ls [--json]                 synto show TASK [--json]
synto attach TASK                 synto send TASK MESSAGE...
synto rename TASK [TITLE...]      synto stop TASK
synto resume TASK [--attach]      synto rm TASK [--force] [--delete-branch]
synto resume --all                (after a crash: every task whose pane vanished)
synto pr ls [TASK]                synto pr add URL [--task TASK]
synto path TASK [--outputs]       synto wait TASK... [--timeout SECS]
synto diff TASK                   synto agents
```

`synto new` run from inside a task (where `$SYNTO_TASK` is set) makes the new task its child,
so an orchestrating agent can fan work out, `synto wait` for it, and read
`$(synto path <child> --outputs)`. `[limits]` in the config caps depth, children and total
running tasks. Claude tasks are told about these commands through their appended system prompt.

## Known gaps

- A new directory may show Claude's "trust this folder" prompt: the task stays `starting` and
  the dashboard says so; answer it in the task's window.
- Only tmux is supported; the `Mux` trait in `synto-mux` is where another backend would go.
  Planned: a [Rex](https://flaviocopes.com/rex/) backend. Its CLI (`rex new`, `send`,
  `capture`, `wait`, with `--json`) maps onto `Mux`, so synto would keep the task layer
  (worktrees, limits, child tasks, PRs) and Rex would host the panes. Waiting on a Linux desktop
  client and a stable CLI (Rex is closed source and in preview).
- Not yet built: recipes (design → approve → implement → review, research fan-out/synthesis),
  sub-agent rows in the task tree with a transcript viewer, a project knowledge base, and
  status hooks for non-Claude agents.

## Development

```bash
make build    make test    make lint    make fmt
./scripts/smoke.sh   # end-to-end against a private tmux server
```
