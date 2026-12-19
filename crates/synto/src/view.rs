//! Presentation helpers shared by the CLI and the TUI.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde_json::{Value, json};
use synto_core::claude::Usage;
use synto_store::{Status, Task, now_millis};

/// Tasks in tree order (parents before their children), with depth.
pub fn tree(tasks: &[Task]) -> Vec<(usize, &Task)> {
    let ids: HashSet<i64> = tasks.iter().map(|t| t.id).collect();
    let mut children: HashMap<Option<i64>, Vec<&Task>> = HashMap::new();
    for task in tasks {
        // Orphans (parent removed) are shown at the top level.
        let parent = task.parent_id.filter(|parent| ids.contains(parent));
        children.entry(parent).or_default().push(task);
    }
    let mut out = Vec::with_capacity(tasks.len());
    let mut stack: Vec<(usize, &Task)> = children
        .get(&None)
        .map(|roots| roots.iter().rev().map(|t| (0, *t)).collect())
        .unwrap_or_default();
    while let Some((depth, task)) = stack.pop() {
        out.push((depth, task));
        if let Some(kids) = children.get(&Some(task.id)) {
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

pub fn task_json(task: &Task) -> Value {
    json!({
        "id": task.id,
        "handle": task.handle,
        "title": task.title,
        "name": task.name(),
        "project": task.project,
        "agent": task.agent,
        "status": task.status.as_str(),
        "exit_code": task.exit_code,
        "dir": task.dir,
        "task_dir": task.task_dir,
        "outputs": format!("{}/outputs", task.task_dir),
        "repo": task.repo,
        "branch": task.branch,
        "base_ref": task.base_ref,
        "parent": task.parent_id,
        "session_id": task.session_id,
        "transcript": task.transcript_path,
        "created_at": task.created_at,
        "updated_at": task.updated_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn task(id: i64, parent: Option<i64>) -> Task {
        Task {
            id,
            handle: format!("t{id}"),
            project: None,
            title: None,
            agent: "claude".to_owned(),
            dir: String::new(),
            task_dir: String::new(),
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
        }
    }

    #[test]
    fn tree_orders_children_under_parents() {
        let tasks = [
            task(1, None),
            task(2, None),
            task(3, Some(1)),
            task(4, Some(2)),
            task(5, Some(3)),
            task(6, Some(99)),
        ];
        let order: Vec<_> = tree(&tasks)
            .into_iter()
            .map(|(depth, t)| format!("{depth}:{}", t.id))
            .collect();
        assert_eq!(order, ["0:1", "1:3", "2:5", "0:2", "1:4", "0:6"]);
    }
}
