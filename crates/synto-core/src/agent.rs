//! Turning an [`AgentConfig`] into the shell command a worker's pane runs.

use std::path::Path;

use crate::config::{AgentConfig, AgentKind};
use crate::shell::{file_contents, quote};

/// Per-worker values the command line is built from.
#[derive(Debug, Clone)]
pub struct LaunchContext<'a> {
    pub worker_id: &'a str,
    pub worker_dir: &'a Path,
    pub outputs_dir: &'a Path,
    /// File holding the initial prompt, if the worker has one.
    pub prompt_file: Option<&'a Path>,
    /// File holding synto's instructions for the agent.
    pub system_prompt_file: Option<&'a Path>,
    /// Claude hook settings file.
    pub settings_file: Option<&'a Path>,
    pub session_id: Option<&'a str>,
    /// Absolute path of the running synto binary, for hook callbacks.
    pub synto_exe: &'a Path,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchMode {
    Start,
    Resume,
}

/// Whether the agent reports its own status through hooks. Agents that don't
/// are shown as `running` until their process exits.
pub fn reports_status(agent: &AgentConfig) -> bool {
    agent.kind == AgentKind::Claude
}

/// The agent's own command line.
pub fn agent_command(agent: &AgentConfig, ctx: &LaunchContext<'_>, mode: LaunchMode) -> String {
    match agent.kind {
        AgentKind::Claude => claude_command(agent, ctx, mode),
        AgentKind::Generic => generic_command(agent, ctx, mode),
    }
}

/// The full pane command: the agent, then an exit report back to synto, then
/// a shell left open in the worker's directory so its output stays readable.
pub fn pane_command(agent_command: &str, ctx: &LaunchContext<'_>) -> String {
    let synto = quote(&ctx.synto_exe.to_string_lossy());
    format!(
        "{agent_command}; code=$?; {synto} hook exit --code \"$code\"; \
         printf '\\n[synto] agent exited with code %s; this is a shell in the worker directory.\\n' \"$code\"; \
         exec \"${{SHELL:-/bin/sh}}\""
    )
}

fn claude_command(agent: &AgentConfig, ctx: &LaunchContext<'_>, mode: LaunchMode) -> String {
    let mut words = vec![quote(&agent.command)];
    words.extend(agent.args.iter().map(|arg| quote(arg)));
    if let Some(settings) = ctx.settings_file {
        words.push("--settings".to_owned());
        words.push(quote(&settings.to_string_lossy()));
    }
    // Appended system prompts aren't stored with the conversation, so a
    // resumed one needs it again.
    if let (true, Some(file)) = (agent.system_prompt, ctx.system_prompt_file) {
        words.push("--append-system-prompt".to_owned());
        words.push(file_contents(&file.to_string_lossy()));
    }
    match mode {
        LaunchMode::Start => {
            if let (true, Some(session_id)) = (agent.session_id, ctx.session_id) {
                words.push("--session-id".to_owned());
                words.push(quote(session_id));
            }
            if let Some(prompt) = ctx.prompt_file {
                words.push(file_contents(&prompt.to_string_lossy()));
            }
        }
        LaunchMode::Resume => match (agent.session_id, ctx.session_id) {
            (true, Some(session_id)) => {
                words.push("--resume".to_owned());
                words.push(quote(session_id));
            }
            _ => words.push("--continue".to_owned()),
        },
    }
    words.join(" ")
}

fn generic_command(agent: &AgentConfig, ctx: &LaunchContext<'_>, mode: LaunchMode) -> String {
    let start = agent.start.as_deref().unwrap_or_default();
    let template = match mode {
        LaunchMode::Start => start,
        LaunchMode::Resume => agent.resume.as_deref().unwrap_or(start),
    };
    let prompt = match (mode, ctx.prompt_file) {
        (LaunchMode::Start, Some(file)) => file_contents(&file.to_string_lossy()),
        _ => String::new(),
    };
    template
        .replace("{prompt}", &prompt)
        .replace("{id}", &quote(ctx.worker_id))
        .replace("{worker_dir}", &quote(&ctx.worker_dir.to_string_lossy()))
        .replace("{outputs}", &quote(&ctx.outputs_dir.to_string_lossy()))
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::config::{Config, DEFAULT_CONFIG};

    struct Paths {
        worker_dir: PathBuf,
        outputs: PathBuf,
        prompt: PathBuf,
        system: PathBuf,
        settings: PathBuf,
        exe: PathBuf,
    }

    fn paths() -> Paths {
        Paths {
            worker_dir: "/s/workers/t".into(),
            outputs: "/s/workers/t/outputs".into(),
            prompt: "/s/workers/t/prompt.md".into(),
            system: "/s/workers/t/system.md".into(),
            settings: "/s/workers/t/claude-settings.json".into(),
            exe: "/bin/synto".into(),
        }
    }

    fn ctx<'a>(p: &'a Paths, with_prompt: bool) -> LaunchContext<'a> {
        LaunchContext {
            worker_id: "t",
            worker_dir: &p.worker_dir,
            outputs_dir: &p.outputs,
            prompt_file: with_prompt.then_some(p.prompt.as_path()),
            system_prompt_file: Some(&p.system),
            settings_file: Some(&p.settings),
            session_id: Some("sid-1"),
            synto_exe: &p.exe,
        }
    }

    #[test]
    fn claude_start_and_resume() {
        let config = Config::parse(DEFAULT_CONFIG).unwrap();
        let claude = config.agent("claude").unwrap();
        let p = paths();
        assert_eq!(
            agent_command(claude, &ctx(&p, true), LaunchMode::Start),
            "claude --settings /s/workers/t/claude-settings.json \
             --append-system-prompt \"$(cat /s/workers/t/system.md)\" --session-id sid-1 \
             \"$(cat /s/workers/t/prompt.md)\""
        );
        assert_eq!(
            agent_command(claude, &ctx(&p, true), LaunchMode::Resume),
            "claude --settings /s/workers/t/claude-settings.json \
             --append-system-prompt \"$(cat /s/workers/t/system.md)\" --resume sid-1"
        );

        let mut no_session = claude.clone();
        no_session.session_id = false;
        no_session.system_prompt = false;
        assert_eq!(
            agent_command(&no_session, &ctx(&p, false), LaunchMode::Resume),
            "claude --settings /s/workers/t/claude-settings.json --continue"
        );
    }

    #[test]
    fn generic_templates() {
        let config = Config::parse(DEFAULT_CONFIG).unwrap();
        let codex = config.agent("codex").unwrap();
        let p = paths();
        assert_eq!(
            agent_command(codex, &ctx(&p, true), LaunchMode::Start),
            "codex \"$(cat /s/workers/t/prompt.md)\""
        );
        assert_eq!(
            agent_command(codex, &ctx(&p, false), LaunchMode::Start),
            "codex"
        );
        assert_eq!(
            agent_command(codex, &ctx(&p, true), LaunchMode::Resume),
            "codex resume --last"
        );
        let shell = config.agent("shell").unwrap();
        assert_eq!(
            agent_command(shell, &ctx(&p, true), LaunchMode::Resume),
            "${SHELL:-/bin/sh}"
        );
    }

    #[test]
    fn pane_command_reports_exit() {
        let p = paths();
        let cmd = pane_command("false", &ctx(&p, false));
        assert!(cmd.starts_with("false; code=$?; /bin/synto hook exit --code \"$code\";"));
    }
}
