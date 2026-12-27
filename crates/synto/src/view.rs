//! Presentation helpers shared by the CLI and the TUI.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde_json::{Value, json};
use synto_core::claude::Usage;
use synto_store::{Status, Worker, now_millis};

/// Workers in tree order (parents before their children), with depth.
pub fn tree(workers: &[Worker]) -> Vec<(usize, &Worker)> {
    let ids: HashSet<i64> = workers.iter().map(|t| t.id).collect();
    let mut children: HashMap<Option<i64>, Vec<&Worker>> = HashMap::new();
    for worker in workers {
        // Orphans (parent removed) are shown at the top level.
        let parent = worker.parent_id.filter(|parent| ids.contains(parent));
        children.entry(parent).or_default().push(worker);
    }
    let mut out = Vec::with_capacity(workers.len());
    let mut stack: Vec<(usize, &Worker)> = children
        .get(&None)
        .map(|roots| roots.iter().rev().map(|t| (0, *t)).collect())
        .unwrap_or_default();
    while let Some((depth, worker)) = stack.pop() {
        out.push((depth, worker));
        if let Some(kids) = children.get(&Some(worker.id)) {
            stack.extend(kids.iter().rev().map(|t| (depth + 1, *t)));
        }
    }
    out
}

pub fn glyph(status: Status) -> &'static str {
    match status {
        Status::Starting => "◌",
        Status::Running => "●",
        Status::Waiting => "◉",
        Status::Idle => "○",
        Status::Exited => "✓",
        Status::Killed => "✗",
    }
}

/// `path` with the home directory shortened to `~`.
pub fn tilde(path: &Path) -> String {
    if let Some(home) = dirs::home_dir()
        && let Ok(rest) = path.strip_prefix(&home)
    {
        return Path::new("~").join(rest).to_string_lossy().into_owned();
    }
    path.to_string_lossy().into_owned()
}

/// Compact token count: `950`, `12.3k`, `191k`, `1.2M`.
pub fn tokens(n: u64) -> String {
    let scaled = |n: u64, unit: u64, suffix: &str| {
        let value = n as f64 / unit as f64;
        if value < 100.0 {
            format!("{value:.1}{suffix}")
        } else {
            format!("{value:.0}{suffix}")
        }
    };
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => scaled(n, 1_000, "k"),
        _ => scaled(n, 1_000_000, "M"),
    }
}

/// `191k in (99% cached) · 12.3k out`.
pub fn usage(usage: &Usage) -> String {
    let input = usage.total_input();
    let cached = (usage.cache_read * 100)
        .checked_div(input)
        .unwrap_or_default();
    format!(
        "{} in ({cached}% cached) · {} out",
        tokens(input),
        tokens(usage.output)
    )
}

/// How heavy a Claude worker's conversation is, for the worker list: shown
/// while a refresh runs, once the context passes `warn_tokens`, or once
/// Claude has compacted it (detail was lost, however small it is now).
/// `None` while the conversation is fine.
pub fn context_sign(
    context: u64,
    compactions: u32,
    warn_tokens: u64,
    refreshing: bool,
) -> Option<String> {
    if refreshing {
        return Some("⟳ refreshing".to_owned());
    }
    let mut parts = Vec::new();
    if context >= warn_tokens {
        parts.push(format!("{} ctx", tokens(context)));
    }
    if compactions > 0 {
        parts.push(format!("compacted {compactions}×"));
    }
    (!parts.is_empty()).then(|| format!("⚠ {} · r refresh", parts.join(" · ")))
}

/// Compact age: `42s`, `5m`, `3h`, `2d`.
pub fn age(since_ms: i64) -> String {
    let secs = (now_millis() - since_ms).max(0) / 1000;
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        3600..86400 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86400),
    }
}

/// The summary that starts a view's status line, before the key back:
/// `◉ 2 need you · ● 3 running · ○ 1 idle │ `, in tmux style markup. Empty
/// when nothing is live.
pub fn status_text(statuses: &[Status]) -> String {
    let count = |wanted: &[Status]| {
        statuses
            .iter()
            .filter(|status| wanted.contains(status))
            .count()
    };
    let mut parts = Vec::new();
    let waiting = count(&[Status::Waiting]);
    if waiting > 0 {
        parts.push(format!("#[fg=yellow,bold]◉ {waiting} need you#[default]"));
    }
    let running = count(&[Status::Running, Status::Starting]);
    if running > 0 {
        parts.push(format!("● {running} running"));
    }
    let idle = count(&[Status::Idle]);
    if idle > 0 {
        parts.push(format!("○ {idle} idle"));
    }
    if parts.is_empty() {
        return String::new();
    }
    format!("{} │ ", parts.join(" · "))
}

pub fn worker_json(worker: &Worker) -> Value {
    json!({
        "id": worker.id,
        "handle": worker.handle,
        "session": worker.session,
        "title": worker.title,
        "name": worker.name(),
        "project": worker.project,
        "agent": worker.agent,
        "status": worker.status.as_str(),
        "exit_code": worker.exit_code,
        "dir": worker.dir,
        "worker_dir": worker.worker_dir,
        "outputs": format!("{}/outputs", worker.worker_dir),
        "repo": worker.repo,
        "branch": worker.branch,
        "base_ref": worker.base_ref,
        "parent": worker.parent_id,
        "session_id": worker.session_id,
        "transcript": worker.transcript_path,
        "created_at": worker.created_at,
        "updated_at": worker.updated_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_text_counts_what_needs_attention() {
        let statuses = [
            Status::Waiting,
            Status::Running,
            Status::Starting,
            Status::Idle,
            Status::Exited,
        ];
        assert_eq!(
            status_text(&statuses),
            "#[fg=yellow,bold]◉ 1 need you#[default] · ● 2 running · ○ 1 idle │ "
        );
        assert_eq!(status_text(&[Status::Exited]), "");
    }

    #[test]
    fn token_counts_are_compact() {
        assert_eq!(tokens(950), "950");
        assert_eq!(tokens(12_345), "12.3k");
        assert_eq!(tokens(191_000), "191k");
        assert_eq!(tokens(1_234_567), "1.2M");
        let u = Usage {
            input: 10,
            cache_write: 90,
            cache_read: 900,
            output: 50,
        };
        assert_eq!(usage(&u), "1.0k in (90% cached) · 50 out");
        assert_eq!(usage(&Usage::default()), "0 in (0% cached) · 0 out");
    }

    #[test]
    fn context_sign_flags_heavy_or_compacted_conversations() {
        assert_eq!(context_sign(10_000, 0, 150_000, false), None);
        assert_eq!(
            context_sign(162_000, 0, 150_000, false).as_deref(),
            Some("⚠ 162k ctx · r refresh")
        );
        assert_eq!(
            context_sign(20_000, 2, 150_000, false).as_deref(),
            Some("⚠ compacted 2× · r refresh")
        );
        assert_eq!(
            context_sign(200_000, 1, 150_000, true).as_deref(),
            Some("⟳ refreshing")
        );
    }

    fn worker(id: i64, parent: Option<i64>) -> Worker {
        Worker {
            id,
            handle: format!("t{id}"),
            session: "0".to_owned(),
            project: None,
            title: None,
            agent: "claude".to_owned(),
            dir: String::new(),
            worker_dir: String::new(),
            repo: None,
            branch: None,
            base_ref: None,
            tmux_window: None,
            tmux_pane: None,
            tmux_server: None,
            status: Status::Running,
            exit_code: None,
            session_id: None,
            transcript_path: None,
            parent_id: parent,
            created_at: 0,
            updated_at: 0,
            refreshing_since: None,
        }
    }

    #[test]
    fn tree_orders_children_under_parents() {
        let workers = [
            worker(1, None),
            worker(2, None),
            worker(3, Some(1)),
            worker(4, Some(2)),
            worker(5, Some(3)),
            worker(6, Some(99)),
        ];
        let order: Vec<_> = tree(&workers)
            .into_iter()
            .map(|(depth, t)| format!("{depth}:{}", t.id))
            .collect();
        assert_eq!(order, ["0:1", "1:3", "2:5", "0:2", "1:4", "0:6"]);
    }
}
