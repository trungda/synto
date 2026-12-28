# CLAUDE.md - synto

synto runs many coding agents in tmux and supervises them from a TUI. See `README.md` for
user-facing behavior.

## Commands

```bash
make build              # cargo build --workspace --all-targets
make test               # cargo test --workspace (tmux tests use a private -L socket)
make lint               # clippy -D warnings, cargo machete, rustdoc -D warnings
make fmt                # cargo +nightly fmt --all + dprint fmt
./scripts/smoke.sh      # end-to-end: real tmux server, throwaway SYNTO_HOME, fake claude
./scripts/perf.sh       # dashboard latency/CPU against N fake workers (SYNTO_TRACE=1 timings)
```

## Crates

| crate         | role                                                                      |
| ------------- | ------------------------------------------------------------------------- |
| `synto-store` | SQLite state (`workers`, `events`, `prs`), schema in `schema.rs`          |
| `synto-mux`   | `Mux` trait (terminal backends) + the `Tmux` backend                      |
| `synto-core`  | config, agent command building, Claude hooks/transcripts, worktrees, ops  |
| `synto`       | binary: clap CLI (`cli.rs`), hook entry (`hook.rs`), ratatui TUI (`tui/`) |

## Invariants

- synto is backend-agnostic: only `synto-mux/src/tmux.rs` knows tmux. Everything else goes through
  the `Mux` trait, with opaque `TermRef`s for terminals and opaque dashboard names; the schema
  stores `term`/`term_instance`, never backend ids by name. `Synto::open` (`backend()` in
  `ops.rs`) is the one place a backend is chosen, from `backend =` in the config. Code stays
  generic over `M: Mux` (no `dyn`).
- The core is agent-agnostic. Agent-specific behavior lives behind `AgentKind` in
  `synto-core/src/agent.rs` (command lines) and `claude.rs` (hooks, transcripts). Generic agents
  must keep working with no hooks at all.
- `synto hook` must never print or fail visibly: Claude may treat hook stdout as context. Errors
  go to `$SYNTO_HOME/hook.log`.
- Never touch the user's global agent config. Claude hooks are installed per launch via
  `--settings`.
- Workers have three identities: `id` (SQLite integer, AUTOINCREMENT, carried in `SYNTO_WORKER`),
  `handle` (generated from the prompt, never changes; names directories, branches and tmux
  windows) and `title` (editable display name). Never key anything outside SQLite on the title.
- Workers belong to a synto `session` (a column, like a tmux session): `synto` opens a dashboard on
  a new one, `synto attach` an earlier one. A session exists exactly while it has workers;
  children always join their parent's. Not to be confused with `session_id`, the agent's
  conversation. With tmux, all workers' windows live in one tmux session nobody attaches to; each dashboard
  is a tmux session of its own (dashboard in window 0) that its loader links its workers' windows
  into.
- synto has one user: make breaking changes freely, with no migrations or compatibility shims.
  The schema lives in `synto-store/src/schema.rs`; when it changes, bump `SCHEMA_VERSION`, and
  synto refuses older databases (delete `~/.synto/synto.db*` to start over).
- tmux session targets are always `=<session>:`; without the colon tmux can resolve the name to a
  window in the caller's session.
- Tests that need tmux use a private `-L` socket and kill their server on drop. Never create
  sessions on the user's default server from tests.
- Tests use `FakeMux` (in `ops.rs`) for operation logic; only `synto-mux` and `smoke.sh` talk to a
  real tmux.

## Style

Follows rdb-kv conventions: workspace lints (`warnings = "deny"`, clippy `str_to_string`, strict
rustdoc), `rustfmt.toml` import grouping, `thiserror` in library crates, `anyhow` in the binary,
`let ... else` for short failure paths.
