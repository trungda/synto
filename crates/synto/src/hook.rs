//! `synto hook <event>`: the callback agents' hooks invoke.

use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;

use synto_core::claude;
use synto_core::config::{AgentKind, Config};
use synto_core::hook::{self, HookEvent};
use synto_core::ops::{auto_refresh_due, spawn_refresh, worker_from_env};
use synto_core::paths::Home;
use synto_store::Store;

/// Applies the event and swallows every error into `hook.log`. `worker` and
/// `home` come from the hook command line when synto wrote it; the environment
/// is only a fallback, since agent sandboxes may strip it.
pub fn run(event: &str, code: Option<i64>, worker: Option<String>, home: Option<PathBuf>) {
    let Some(worker_key) = worker.or_else(worker_from_env) else {
        // Not a synto-launched agent.
        return;
    };
    let home = match home {
        Some(root) => Home::at(root),
        None => {
            let Ok(home) = Home::discover() else {
                return;
            };
            home
        }
    };
    if let Err(err) = apply(&home, &worker_key, event, code) {
        log(&home, &format!("{worker_key} {event}: {err:#}"));
    }
}

fn apply(home: &Home, worker_key: &str, event: &str, code: Option<i64>) -> anyhow::Result<()> {
    let event: HookEvent = event.parse().map_err(anyhow::Error::msg)?;
    let mut payload = String::new();
    if !std::io::stdin().is_terminal() {
        std::io::stdin().read_to_string(&mut payload)?;
    }
    let store = Store::open(&home.db())?;
    hook::apply(&store, worker_key, event, &payload, code)?;
    if event == HookEvent::Stop {
        maybe_auto_refresh(home, &store, worker_key, &payload)?;
    }
    Ok(())
}

/// At the end of a turn, starts a background refresh if auto-refresh is on
/// and the conversation has grown past `refresh.auto_tokens`.
fn maybe_auto_refresh(
    home: &Home,
    store: &Store,
    worker_key: &str,
    payload: &str,
) -> anyhow::Result<()> {
    let config = Config::load_or_init(&home.config())?;
    if !config.refresh.auto {
        return Ok(());
    }
    let worker = store.find(worker_key)?;
    let claude_worker = config
        .agents
        .get(&worker.agent)
        .is_some_and(|agent| agent.kind == AgentKind::Claude);
    let payload: serde_json::Value = serde_json::from_str(payload).unwrap_or_default();
    let transcript = payload["transcript_path"]
        .as_str()
        .or(worker.transcript_path.as_deref())
        .map(PathBuf::from);
    let (true, Some(transcript)) = (claude_worker, transcript) else {
        return Ok(());
    };
    let Some(context) = claude::context_tokens(&transcript) else {
        return Ok(());
    };
    let last_failure = store
        .events_of_kind(worker.id, "refresh-failed")?
        .last()
        .map(|event| event.ts);
    if !auto_refresh_due(&config.refresh, &worker, context, last_failure) {
        return Ok(());
    }
    let detail = serde_json::json!({ "context": context }).to_string();
    store.record_event(worker.id, "synto", "auto-refresh", Some(&detail))?;
    let exe = synto_core::exe::current()?;
    spawn_refresh(&exe, home.root(), worker.id)?;
    Ok(())
}

fn log(home: &Home, line: &str) {
    let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(home.hook_log())
    else {
        return;
    };
    let _ = writeln!(file, "{} {line}", synto_store::now_millis());
}
