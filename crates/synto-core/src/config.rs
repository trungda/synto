//! `config.toml`: agent definitions, terminal backend settings and spawn limits.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

use crate::error::IoContext;
use crate::{Error, Result};

/// Written to `config.toml` the first time synto runs.
pub const DEFAULT_CONFIG: &str = r#"# synto configuration. Edit freely; synto re-reads it on every command.

# Agent used when `synto new` is given no `--agent`.
default_agent = "claude"

# What keeps the agents' terminals alive. Only "tmux" today.
backend = "tmux"
# Show worker statuses and the key back to the dashboard in the dashboard's
# status line (synto's own only; your other tmux sessions are untouched).
status_line = true
# One key, no prefix, that goes back to the dashboard from a worker
# ("F12", "C-]" for Ctrl-], "M-q" for Alt-q). It only acts inside synto's
# dashboards; elsewhere the key works as before. "" turns it off.
back_key = "F12"

[tmux]
# Every worker is a window in this tmux session.
session = "synto"
# `tmux -L <socket>`; leave unset to use your normal tmux server.
# socket = "synto"

[editor]
# What `o` in the dashboard opens a worker's repo with; the directory is appended.
# Default: $VISUAL, then $EDITOR, then `code`.
# command = "nvim"
# true: a terminal editor, opened in a terminal next to the agent's.
# false: a GUI editor, launched in the background. Default: guessed from command.
# terminal = true

[limits]
# Refuse `synto new` beyond these, so an orchestrating agent can't run away.
max_running = 16
max_depth = 2
max_children = 8

[refresh]
# A long-lived worker's conversation grows; past a point Claude compacts it
# (losing detail) and answers get worse. Refreshing checkpoints the worker's
# notes and continues in a fresh conversation primed with them (`r`).
# Flag workers whose context passes this many tokens.
warn_tokens = 150000
# Refresh automatically, between turns, once the context passes `auto_tokens`.
auto = false
auto_tokens = 200000

# kind = "claude": full integration (hooks for status, exact resume, sub-agents).
[agents.claude]
kind = "claude"
command = "claude"
# Extra arguments added to every launch, e.g. ["--model", "opus"].
args = []
# Pass `--session-id` so `synto resume` reopens exactly this conversation.
session_id = true
# Tell the agent about synto (outputs dir, `synto new` for delegation).
system_prompt = true

# kind = "generic": any terminal program. `{prompt}` expands to the prompt,
# `{id}`, `{worker_dir}` and `{outputs}` to the worker's values. Status comes from
# the process exiting; resume runs `resume` in the worker's directory.
# Experimental: Codex and opencode are untested with synto so far (Claude Code
# is first-class; more agents are on the roadmap). Check each agent's `--help`.
[agents.codex]
kind = "generic"
start = "codex {prompt}"
resume = "codex resume --last"

[agents.opencode]
kind = "generic"
start = "opencode --prompt {prompt}"
resume = "opencode --continue"

# A plain shell, handy for trying synto out.
[agents.shell]
kind = "generic"
start = "${SHELL:-/bin/sh}"
"#;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "default_agent")]
    pub default_agent: String,
    /// The terminal backend (`tmux`).
    #[serde(default = "default_backend")]
    pub backend: String,
    /// Put worker statuses and the way back to the dashboard in the
    /// dashboard's status line.
    #[serde(default = "default_true")]
    pub status_line: bool,
    /// One key back to the dashboard from a worker (empty: none).
    #[serde(default = "default_back_key")]
    pub back_key: String,
    /// Settings of the `tmux` backend.
    #[serde(default)]
    pub tmux: TmuxConfig,
    #[serde(default)]
    pub editor: EditorConfig,
    #[serde(default)]
    pub limits: Limits,
    #[serde(default)]
    pub refresh: RefreshConfig,
    #[serde(default)]
    pub agents: BTreeMap<String, AgentConfig>,
}

/// When a worker's conversation counts as heavy, and whether synto refreshes
/// it on its own.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefreshConfig {
    /// Context size (tokens) past which a worker is flagged.
    #[serde(default = "default_warn_tokens")]
    pub warn_tokens: u64,
    /// Refresh automatically between turns once past `auto_tokens`.
    #[serde(default)]
    pub auto: bool,
    #[serde(default = "default_auto_tokens")]
    pub auto_tokens: u64,
}

impl Default for RefreshConfig {
    fn default() -> Self {
        RefreshConfig {
            warn_tokens: default_warn_tokens(),
            auto: false,
            auto_tokens: default_auto_tokens(),
        }
    }
}

fn default_warn_tokens() -> u64 {
    150_000
}

fn default_auto_tokens() -> u64 {
    200_000
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TmuxConfig {
    #[serde(default = "default_session")]
    pub session: String,
    pub socket: Option<String>,
}

impl Default for TmuxConfig {
    fn default() -> Self {
        TmuxConfig {
            session: default_session(),
            socket: None,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditorConfig {
    /// Shell command the directory is appended to.
    pub command: Option<String>,
    /// Whether it runs in a terminal rather than as a GUI app.
    pub terminal: Option<bool>,
}

/// GUI editors' command names, for guessing `editor.terminal`.
const GUI_EDITORS: &[&str] = &[
    "code",
    "code-insiders",
    "codium",
    "cursor",
    "windsurf",
    "zed",
    "subl",
    "mate",
    "idea",
    "fleet",
    "rustrover",
    "goland",
    "clion",
    "pycharm",
    "webstorm",
    "open",
];

impl EditorConfig {
    /// The editor command and whether it is a terminal editor, from the
    /// config, then `$VISUAL` / `$EDITOR`, then `code`.
    pub fn resolve(&self) -> (String, bool) {
        let command = self
            .command
            .clone()
            .or_else(|| std::env::var("VISUAL").ok())
            .or_else(|| std::env::var("EDITOR").ok())
            .filter(|command| !command.trim().is_empty())
            .unwrap_or_else(|| "code".to_owned());
        let terminal = self.terminal.unwrap_or_else(|| {
            let program = command.split_whitespace().next().unwrap_or_default();
            let name = program.rsplit('/').next().unwrap_or(program);
            !GUI_EDITORS.contains(&name)
        });
        (command, terminal)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    #[serde(default = "default_max_running")]
    pub max_running: usize,
    #[serde(default = "default_max_depth")]
    pub max_depth: usize,
    #[serde(default = "default_max_children")]
    pub max_children: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_running: default_max_running(),
            max_depth: default_max_depth(),
            max_children: default_max_children(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentKind {
    Claude,
    Generic,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentConfig {
    pub kind: AgentKind,
    /// Executable for `kind = "claude"`.
    #[serde(default = "default_claude_command")]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default = "yes")]
    pub session_id: bool,
    #[serde(default = "yes")]
    pub system_prompt: bool,
    /// Command template for `kind = "generic"`.
    pub start: Option<String>,
    pub resume: Option<String>,
}

impl Config {
    /// Loads `path`, writing [`DEFAULT_CONFIG`] there first if it is missing.
    pub fn load_or_init(path: &Path) -> Result<Self> {
        if !path.exists() {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .context(|| format!("create {}", parent.display()))?;
            }
            std::fs::write(path, DEFAULT_CONFIG).context(|| format!("write {}", path.display()))?;
        }
        let text = std::fs::read_to_string(path).context(|| format!("read {}", path.display()))?;
        Self::parse(&text).map_err(|message| Error::Config {
            path: path.display().to_string(),
            message,
        })
    }

    pub fn parse(text: &str) -> std::result::Result<Self, String> {
        let config: Config = toml::from_str(text).map_err(|err| err.to_string())?;
        for (name, agent) in &config.agents {
            if agent.kind == AgentKind::Generic && agent.start.is_none() {
                return Err(format!("agents.{name}: generic agents need `start`"));
            }
        }
        Ok(config)
    }

    pub fn agent(&self, name: &str) -> Result<&AgentConfig> {
        self.agents.get(name).ok_or_else(|| {
            let known: Vec<_> = self.agents.keys().map(String::as_str).collect();
            Error::Invalid(format!(
                "unknown agent `{name}` (configured: {})",
                known.join(", ")
            ))
        })
    }
}

fn default_agent() -> String {
    "claude".to_owned()
}

fn default_back_key() -> String {
    "F12".to_owned()
}

fn default_backend() -> String {
    "tmux".to_owned()
}

fn default_true() -> bool {
    true
}

fn default_session() -> String {
    "synto".to_owned()
}

fn default_claude_command() -> String {
    "claude".to_owned()
}

fn default_max_running() -> usize {
    16
}

fn default_max_depth() -> usize {
    2
}

fn default_max_children() -> usize {
    8
}

fn yes() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_parses() {
        let config = Config::parse(DEFAULT_CONFIG).unwrap();
        assert_eq!(config.default_agent, "claude");
        assert_eq!(config.tmux.session, "synto");
        assert_eq!(config.agent("claude").unwrap().kind, AgentKind::Claude);
        assert_eq!(config.agent("codex").unwrap().kind, AgentKind::Generic);
        assert!(config.agent("nope").is_err());
        assert_eq!(config.refresh.warn_tokens, 150_000);
        assert!(!config.refresh.auto);
        // Configs written before `[refresh]` existed get the same defaults.
        let old = Config::parse("default_agent = \"claude\"\n").unwrap();
        assert_eq!(old.refresh.auto_tokens, 200_000);
    }

    #[test]
    fn editor_kind_is_guessed_from_the_command() {
        let editor = |command: &str, terminal: Option<bool>| {
            EditorConfig {
                command: Some(command.to_owned()),
                terminal,
            }
            .resolve()
        };
        assert_eq!(editor("nvim", None), ("nvim".to_owned(), true));
        assert!(!editor("code --new-window", None).1);
        assert!(!editor("/usr/local/bin/cursor", None).1);
        assert!(editor("code", Some(true)).1);
        let config = Config::parse("[editor]\ncommand = \"zed\"\n").unwrap();
        assert_eq!(config.editor.resolve(), ("zed".to_owned(), false));
    }

    #[test]
    fn generic_agent_requires_start() {
        let err = Config::parse("[agents.x]\nkind = \"generic\"\n").unwrap_err();
        assert!(err.contains("need `start`"), "{err}");
    }

    #[test]
    fn load_or_init_writes_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/config.toml");
        Config::load_or_init(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), DEFAULT_CONFIG);
    }
}
