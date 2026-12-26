//! Status events reported by agents (`synto hook <event>`).
//!
//! Hooks run inside the agent's process tree with `SYNTO_WORKER` set, receive the
//! agent's hook JSON on stdin, and must be fast and silent: they append to the
//! event log and update the worker's status.

use std::str::FromStr;

use serde_json::{Map, Value};
use synto_store::{Status, Store};

use crate::Result;

/// Payload keys worth keeping in the event log (tool responses can be huge).
const KEPT_KEYS: &[&str] = &[
    "hook_event_name",
    "session_id",
    "tool_name",
    "message",
    "notification_type",
    "reason",
    "source",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookEvent {
    SessionStart,
    Prompt,
    Tool,
    Notification,
    Stop,
    SessionEnd,
    /// The agent process exited (reported by synto's pane wrapper).
    Exit,
}

impl HookEvent {
    pub fn as_str(self) -> &'static str {
        match self {
            HookEvent::SessionStart => "session-start",
            HookEvent::Prompt => "prompt",
            HookEvent::Tool => "tool",
            HookEvent::Notification => "notification",
            HookEvent::Stop => "stop",
            HookEvent::SessionEnd => "session-end",
            HookEvent::Exit => "exit",
        }
    }
}

impl FromStr for HookEvent {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        [
            HookEvent::SessionStart,
            HookEvent::Prompt,
            HookEvent::Tool,
            HookEvent::Notification,
            HookEvent::Stop,
            HookEvent::SessionEnd,
            HookEvent::Exit,
        ]
        .into_iter()
        .find(|event| event.as_str() == s)
        .ok_or_else(|| format!("unknown hook event `{s}`"))
    }
}

/// The status a worker moves to on `event`, or `None` to leave it unchanged.
pub fn next_status(event: HookEvent, payload: &Value, current: Status) -> Option<Status> {
    match event {
        HookEvent::SessionStart => {
            (!current.is_live() || current == Status::Starting).then_some(Status::Idle)
        }
        HookEvent::Prompt | HookEvent::Tool => Some(Status::Running),
        HookEvent::Notification => {
            let idle = payload["notification_type"] == "idle_prompt"
                || payload["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("waiting for your input"));
            Some(if idle { Status::Idle } else { Status::Waiting })
        }
        HookEvent::Stop => Some(Status::Idle),
        HookEvent::SessionEnd => None,
        HookEvent::Exit => Some(Status::Exited),
    }
}

/// Applies one hook event to the worker `worker_key` (its id, as passed in
/// `SYNTO_WORKER`, or its handle). `raw_payload` is the hook's stdin.
pub fn apply(
    store: &Store,
    worker_key: &str,
    event: HookEvent,
    raw_payload: &str,
    exit_code: Option<i64>,
) -> Result<()> {
    let payload: Value = serde_json::from_str(raw_payload).unwrap_or(Value::Null);
    let worker = store.find(worker_key)?;

    let session_id = payload["session_id"].as_str();
    let transcript = payload["transcript_path"].as_str();
    if session_id.is_some() || transcript.is_some() {
        store.set_session(worker.id, session_id, transcript)?;
    }

    let next = next_status(event, &payload, worker.status);
    let changed = next.is_some_and(|next| next != worker.status);
    if let Some(next) = next
        && (changed || event == HookEvent::Exit)
    {
        store.set_status(worker.id, next, exit_code.or(worker.exit_code))?;
    }
    // Tool calls fire constantly; only log them when they change the status.
    if event != HookEvent::Tool || changed {
        let kept = summarize(&payload, exit_code);
        store.record_event(worker.id, "hook", event.as_str(), kept.as_deref())?;
    }
    Ok(())
}

fn summarize(payload: &Value, exit_code: Option<i64>) -> Option<String> {
    let mut kept = Map::new();
    if let Value::Object(fields) = payload {
        for key in KEPT_KEYS {
            if let Some(value) = fields.get(*key) {
                kept.insert((*key).to_owned(), value.clone());
            }
        }
    }
    if let Some(code) = exit_code {
        kept.insert("exit_code".to_owned(), code.into());
    }
    (!kept.is_empty()).then(|| Value::Object(kept).to_string())
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use synto_store::{HandleSpec, NewWorker};

    use super::*;

    fn store_with_worker() -> Store {
        let store = Store::open_in_memory().unwrap();
        store
            .insert_worker(&NewWorker {
                handle: HandleSpec::Exact("t".to_owned()),
                agent: "claude".to_owned(),
                ..Default::default()
            })
            .unwrap();
        store
    }

    fn status(store: &Store) -> Status {
        store.find("t").unwrap().status
    }

    #[test]
    fn notification_distinguishes_idle_from_waiting() {
        let n = |payload: Value| next_status(HookEvent::Notification, &payload, Status::Running);
        assert_eq!(
            n(json!({"message": "Claude needs your permission to use Bash"})),
            Some(Status::Waiting)
        );
        assert_eq!(
            n(json!({"notification_type": "idle_prompt"})),
            Some(Status::Idle)
        );
        assert_eq!(
            n(json!({"message": "Claude is waiting for your input"})),
            Some(Status::Idle)
        );
    }

    #[test]
    fn session_start_only_moves_starting_or_dead_workers() {
        let s = |current| next_status(HookEvent::SessionStart, &Value::Null, current);
        assert_eq!(s(Status::Starting), Some(Status::Idle));
        assert_eq!(s(Status::Exited), Some(Status::Idle));
        assert_eq!(s(Status::Running), None);
    }

    #[test]
    fn lifecycle_through_hooks() {
        let store = store_with_worker();
        let start = json!({"session_id": "sid", "transcript_path": "/p/sid.jsonl"}).to_string();
        apply(&store, "1", HookEvent::SessionStart, &start, None).unwrap();
        assert_eq!(status(&store), Status::Idle);
        let worker = store.find("t").unwrap();
        assert_eq!(worker.session_id.as_deref(), Some("sid"));
        assert_eq!(worker.transcript_path.as_deref(), Some("/p/sid.jsonl"));

        apply(&store, "t", HookEvent::Prompt, "{}", None).unwrap();
        assert_eq!(status(&store), Status::Running);
        for _ in 0..5 {
            apply(
                &store,
                "t",
                HookEvent::Tool,
                r#"{"tool_response": "huge"}"#,
                None,
            )
            .unwrap();
        }
        apply(&store, "t", HookEvent::Stop, "", None).unwrap();
        assert_eq!(status(&store), Status::Idle);
        apply(&store, "t", HookEvent::Exit, "", Some(3)).unwrap();
        let worker = store.find("t").unwrap();
        assert_eq!((worker.status, worker.exit_code), (Status::Exited, Some(3)));

        let kinds: Vec<_> = store
            .recent_events(1, 50)
            .unwrap()
            .into_iter()
            .map(|e| e.kind)
            .collect();
        assert_eq!(kinds, ["exit", "stop", "prompt", "session-start"]);
    }
}
