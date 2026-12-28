# synto

**An agent runtime.** synto runs coding agents as **workers**: each has an identity, a
lifecycle, a place in a tree of workers, and state that survives crashes. You supervise them from
a live terminal dashboard; agents use the same runtime to start and wait on other agents. Claude
Code is first-class today; more agents are on the [roadmap](#roadmap).

![synto demo: one agent starts three workers, waits for them, and compares the results](docs/demo.gif)

- **Agents run agents.** A worker can start child workers (`synto new`), wait on them
  (`synto wait`) and read their outputs; you watch and steer the whole tree.
- **Workers outlive everything.** Identity, status, conversation and worktree are on disk, not in
  a process. Close the terminal, crash, reboot: `R` resumes every lost worker in its own
  conversation.
- **Long-lived workers stay sharp.** A worker keeps notes; when its conversation grows heavy, `r`
  continues it in a fresh one primed with those notes.
- **Live status.** Claude Code hooks report each worker's state as it changes (one waiting on you
  shows within ~50 ms), along with its uncommitted files, commits and PRs.
- **Terminals are a backend.** Each worker's agent runs in a terminal the runtime hosts (tmux
  today) and you can jump into it, but you never need to know tmux.

| agent                                         | live status | exact resume       | delegation |
| --------------------------------------------- | ----------- | ------------------ | ---------- |
| [Claude Code](https://claude.com/claude-code) | ✓ (hooks)   | ✓                  | ✓          |
| any other terminal agent (Codex, opencode, …) | until exit  | its resume command | –          |

## Install

```bash
brew install tmux     # or apt install tmux; the tmux backend needs tmux 3.2+
cargo install synto
```

## Use

```bash
synto           # a dashboard on a new, empty session
synto attach    # (or `synto a`) back to the last session you used
```

Press `n`, type what the agent should do, press `enter`. synto names the worker from your prompt,
gives it a git worktree of the repo you launched from (or a scratch dir), and starts the agent.
`enter` jumps into a worker's terminal; `F12` brings the dashboard back.

Workers are grouped in **sessions**. Quitting the dashboard or closing the terminal leaves them
running; `synto attach [NAME]` reopens a session, and `synto ls` lists them all.

| key     | action                                                                   |
| ------- | ------------------------------------------------------------------------ |
| `n`     | new worker: prompt, agent and repo                                       |
| `enter` | jump to the worker's terminal (the footer shows the key back)            |
| `s`     | shell in the repo the agent last worked in                               |
| `o`     | open that repo in your editor (`[editor]` in the config)                 |
| `m`     | type a message into the agent                                            |
| `e`     | rename the worker                                                        |
| `r`     | refresh a live worker (see below); resume a stopped one                  |
| `R`     | resume the session's workers lost in a crash or reboot                   |
| `x`     | stop: end the agent, keep dir / worktree / history                       |
| `d`     | diff of the worker's worktree since it started                           |
| `D`     | remove: terminal, worktree, worker dir, history (`F` forces)             |
| `a`     | show / hide stopped workers                                              |
| drag    | select text in the screen pane; releasing the button copies it            |
| `j` `k` | move · `g` `G` top / bottom · `?` help · `q` quit (workers keep running) |

Status: `●` running · `◉` waiting for you · `○` idle · `◌` starting · `✓` exited · `✗` killed.
`±N` is the number of files with uncommitted changes in the worker's worktree.

## Workers

A worker is one agent and everything the runtime keeps about it: a number, a handle that names
its directory and branch, an editable title, its parent and session, its conversation, status
history and PRs. Its files live in `~/.synto/workers/<handle>/` (prompt, notes, `outputs/`) and
its code in its own git worktree.

**Delegation.** `synto new` run inside a worker makes the new worker its child, in the same
session. Claude workers are told how: fan work out, `synto wait` for it, read
`$(synto path <child> --outputs)`. `[limits]` in the config caps depth, children and running
workers. Removing a worker keeps its children: they move up to its parent, or to the top level.

**Long-lived workers.** Each Claude worker keeps running notes in `notes.md`: findings,
decisions, open questions, next steps. When its conversation grows heavy, the list flags it `⚠`,
and `r` refreshes it: the worker finishes its turn and updates its notes, then continues in a new
conversation (same handle, directory and branch) that starts from them. Set
`[refresh] auto = true` to do this automatically between turns.

**Pull requests** an agent opens are recorded with its worker, from `gh pr create` output, the
transcript and the branches it pushed; the detail pane shows title, state, checks and URL.

### CLI

The dashboard does everything; the CLI is the runtime's interface for agents and scripts. WORKER
is a worker's number or handle.

```
synto new [PROMPT] [-a AGENT] [-r REPO] [--session NAME] ...   # prints the new worker's handle
synto wait WORKER... [--timeout SECS]   synto path WORKER [--outputs]
synto ls [--json]                       synto show WORKER [--json]
synto send WORKER MESSAGE...            synto stop | resume | refresh | rm WORKER
```

`synto --help` lists everything.

## Architecture

```
you ── terminal app (iTerm, Ghostty) ── renders text, sends keys
               │
┌──────────────▼──────────────────────────────────────────────────────┐
│ synto (binary)      dashboard (ratatui) · CLI · `synto hook`        │
├─────────────────────────────────────────────────────────────────────┤
│ synto-core          the runtime: workers and sessions, lifecycle    │
│                     (new / stop / resume / refresh / rm), worker    │
│                     tree, agents (AgentKind), worktrees, config     │
├──────────────────┬─────────────────────────────┬────────────────────┤
│                  │ Mux trait                   │ records            │
│                  │ spawn · terms · capture ·   │                    │
│                  │ send_text · kill ·          │                    │
│                  │ dashboards                  │                    │
│ ┌────────────────▼───────────────────┐ ┌───────▼─────────────────┐  │
│ │ synto-mux: terminal backends       │ │ synto-store             │  │
│ │   tmux      today                  │ │ SQLite (WAL): workers,  │  │
│ │   process   headless (planned)     │ │ events, prs             │  │
│ │   pty       synto-held (planned)   │ └───────▲─────────────────┘  │
│ └────────────────┬───────────────────┘         │                    │
└──────────────────┼─────────────────────────────┼────────────────────┘
                   │ hosts one terminal          │ status: exit code,
                   ▼ per worker                  │ Claude hooks
     claude · codex · any CLI agent ─────────────┘ → `synto hook`
     (cwd: git worktree or scratch dir)
```

- **The runtime owns the state; backends own terminals.** A backend only starts, lists, reads,
  types into and kills terminals (the `Mux` trait), so everything above it works the same on any
  backend. Only `synto-mux/src/tmux.rs` knows tmux; `backend =` in the config picks one.
- **Status never depends on the terminal.** Every worker runs `<agent>; synto hook exit`, so any
  agent's exit is recorded. Claude workers also report through hooks installed per launch with
  `--settings`; your global Claude config is untouched.
- **Resume.** Claude workers start with `--session-id` and resume with `--resume`; other agents
  run their configured `resume` command.
- **With tmux**, the server holds each agent's terminal, so agents outlive the dashboard. Worker
  terminals live in one hidden tmux session; each dashboard is a session of its own with its
  workers linked in.

## Configuration

`~/.synto/config.toml` is created on first run, with comments:

```toml
[agents.claude]
kind = "claude" # hooks, exact resume, sub-agents
args = ["--model", "opus"]

[agents.codex]
kind = "generic" # any terminal program
start = "codex {prompt}"
resume = "codex resume --last"
```

## Known gaps

- A new directory may show Claude's "trust this folder" prompt; answer it in the worker's terminal.
- Workers running dev servers can collide on ports.

## Roadmap

The runtime grows first; backends and views follow.

1. **Runtime core**, the same on every backend: `synto done` (a worker reports it has finished,
   with a result), budgets per worker and per tree, restart policies for supervisors,
   `synto wait --any`, and agent specs (a file that describes a worker so it can be started again
   or shared).
2. **Headless workers** through a process backend: `claude -p`, SDK agents and scripts, with no
   terminal, output to a log, and the same tree and status. Each worker picks its backend.
3. **A live terminal inside the dashboard**: watch and type into a worker without leaving the
   list.
4. **A PTY backend** where synto holds each agent's terminal itself: replay, status for any agent
   from terminal signals, remote clients, Windows.

Alongside: more first-class agents (Codex, Gemini CLI, opencode), landing a worker's work (review,
merge, PR), notifications, driving synto from another device, and port and environment isolation.

## Development

```bash
make build    make test    make lint    make fmt
./scripts/smoke.sh   # end-to-end against a private tmux server
./scripts/perf.sh    # dashboard latency and CPU against fake workers
```

The name is from the Greek _syntonistís_ (συντονιστής), "coordinator".
