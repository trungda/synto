//! Claude Code integration: per-worker hook settings and transcript reading.
//!
//! The transcript layout (`<session>.jsonl` plus
//! `<session>/subagents/agent-<id>.{jsonl,meta.json}`) is Claude Code's
//! internal format, not a documented API. Everything here parses leniently and
//! returns `None` / empty on anything unexpected rather than failing.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::ops::AddAssign;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::pr::{self, PrRef, Push};
use crate::shell::quote;

/// Claude hook event -> `synto hook <event>` argument.
const HOOKS: &[(&str, &str, bool)] = &[
    ("SessionStart", "session-start", false),
    ("UserPromptSubmit", "prompt", false),
    ("PostToolUse", "tool", true),
    ("Notification", "notification", false),
    ("Stop", "stop", false),
    ("SessionEnd", "session-end", false),
];

/// Settings file passed with `claude --settings`, so only synto-launched
/// sessions report to synto and the user's global settings stay untouched.
///
/// The worker and home are baked into the command rather than read from
/// `SYNTO_WORKER` / `SYNTO_HOME`: wrappers that sandbox Claude (e.g. declawd) can
/// strip the environment before hooks run.
///
/// The worker may edit its notes file (outside its working directory) without
/// a permission prompt, so a refresh's checkpoint never stalls on one.
pub fn settings_json(synto_exe: &Path, home: &Path, worker_id: i64, notes: &Path) -> Value {
    // `//` starts an absolute path in Claude's permission rules.
    let workers = format!("Read(/{}/workers/**)", home.display());
    let exe = quote(&synto_exe.to_string_lossy());
    let home = quote(&home.to_string_lossy());
    let mut hooks = serde_json::Map::new();
    for (event, arg, tool_event) in HOOKS {
        let mut entry = json!({
            "hooks": [{ "type": "command", "command": format!("{exe} hook {arg} --worker {worker_id} --home {home}") }]
        });
        if *tool_event {
            entry["matcher"] = json!("*");
        }
        hooks.insert((*event).to_owned(), json!([entry]));
    }
    // `//` starts an absolute path in Claude's permission rules.
    let notes = format!("/{}", notes.display());
    let mut allow = vec![format!("Read({notes})"), format!("Edit({notes})")];
    // Delegating never stalls on a permission prompt: starting and waiting
    // on child workers, and reading their outputs. Commands that stop or
    // remove workers still ask.
    allow.extend(
        DELEGATION_COMMANDS
            .iter()
            .map(|command| format!("Bash(synto {command}:*)")),
    );
    allow.push(workers);
    json!({
        "hooks": hooks,
        "permissions": { "allow": allow },
    })
}

/// `synto` subcommands a worker may run without a permission prompt.
const DELEGATION_COMMANDS: &[&str] = &["new", "wait", "path", "ls", "show", "pr add", "pr ls"];

/// Whether `text` is a settings file [`settings_json`] wrote, i.e. one synto may
/// overwrite. Anything else (a file the user wrote, or one checked into the
/// repo) is left alone.
pub fn is_synto_settings(text: &str) -> bool {
    let Ok(Value::Object(settings)) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    let Some(Value::Object(hooks)) = settings.get("hooks") else {
        return false;
    };
    // Besides hooks, synto writes only its own permission rules: the notes
    // file, delegation commands and reading workers' directories.
    let synto_rule = |rule: &str| {
        rule.ends_with("/notes.md)")
            || rule.starts_with("Bash(synto ")
            || (rule.starts_with("Read(") && rule.ends_with("/workers/**)"))
    };
    let only_synto_rules = |permissions: &Value| {
        permissions.as_object().is_some_and(|permissions| {
            permissions.keys().all(|key| key == "allow")
                && permissions["allow"].as_array().is_some_and(|rules| {
                    rules
                        .iter()
                        .all(|rule| rule.as_str().is_some_and(synto_rule))
                })
        })
    };
    settings
        .iter()
        .all(|(key, value)| key == "hooks" || (key == "permissions" && only_synto_rules(value)))
        && hooks
            .values()
            .flat_map(|entries| entries.as_array().into_iter().flatten())
            .all(|entry| {
                entry["hooks"].as_array().is_some_and(|hooks| {
                    hooks.iter().all(|hook| {
                        hook["command"].as_str().is_some_and(|command| {
                            command.contains(" hook ") && command.contains(" --worker ")
                        })
                    })
                })
            })
}

/// What an agent (or sub-agent) did most recently, from its transcript.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Activity {
    /// Latest assistant text.
    pub last_text: Option<String>,
    /// Latest tool call, e.g. `Bash: cargo test`.
    pub last_tool: Option<String>,
}

/// Reads the tail of a transcript for the latest text and tool call.
pub fn read_activity(transcript: &Path) -> Activity {
    let mut activity = Activity::default();
    let Some(tail) = read_tail(transcript, 512 * 1024) else {
        return activity;
    };
    for line in tail.lines().rev() {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if entry["type"] != "assistant" {
            continue;
        }
        let Some(content) = entry["message"]["content"].as_array() else {
            continue;
        };
        for item in content.iter().rev() {
            match item["type"].as_str() {
                Some("text") if activity.last_text.is_none() => {
                    let text = item["text"].as_str().unwrap_or_default().trim();
                    if !text.is_empty() {
                        activity.last_text = Some(text.to_owned());
                    }
                }
                Some("tool_use") if activity.last_tool.is_none() => {
                    activity.last_tool = Some(describe_tool(item));
                }
                _ => {}
            }
        }
        if activity.last_text.is_some() && activity.last_tool.is_some() {
            break;
        }
    }
    activity
}

/// Whether the session is mid-turn or done, from the end of its transcript:
/// `Some(true)` while Claude is working, `Some(false)` once its turn ended
/// (or was interrupted), `None` if the transcript says nothing yet. A fallback
/// for sessions whose hooks don't run; a turn blocked on a permission prompt
/// still reads as working.
pub fn is_working(transcript: &Path) -> Option<bool> {
    let tail = read_tail(transcript, 256 * 1024)?;
    for line in tail.lines().rev() {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let message = &entry["message"];
        match entry["type"].as_str() {
            Some("system") if entry["subtype"] == "turn_duration" => return Some(false),
            Some("assistant") => return Some(message["stop_reason"] != "end_turn"),
            Some("user") if entry["isMeta"] != true => {
                let text = match &message["content"] {
                    Value::String(text) => text.as_str(),
                    Value::Array(items) => items
                        .iter()
                        .find_map(|item| item["text"].as_str())
                        .unwrap_or_default(),
                    _ => "",
                };
                return Some(!text.starts_with("[Request interrupted"));
            }
            _ => {}
        }
    }
    None
}

/// A sub-agent spawned by a Claude session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subagent {
    pub agent_id: String,
    pub description: String,
    pub agent_type: String,
    pub finished: bool,
    /// Last write to its transcript, in Unix milliseconds.
    pub updated_ms: i64,
    pub last_tool: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubagentMeta {
    #[serde(default)]
    description: String,
    #[serde(default)]
    agent_type: String,
    #[serde(default)]
    finished: bool,
}

/// Claude Code's config directory: `$CLAUDE_CONFIG_DIR`, else `~/.claude`.
pub fn config_dir() -> Option<PathBuf> {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".claude")))
}

/// Transcript of session `session_id`, for sessions whose hooks never reported
/// one: `<config>/projects/<encoded cwd>/<session_id>.jsonl`.
pub fn find_transcript(config: &Path, session_id: &str) -> Option<PathBuf> {
    let name = format!("{session_id}.jsonl");
    std::fs::read_dir(config.join("projects"))
        .ok()?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path().join(&name))
        .find(|path| path.is_file())
}

/// Tokens billed for a session's model calls.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    /// Uncached input tokens.
    pub input: u64,
    pub cache_write: u64,
    pub cache_read: u64,
    pub output: u64,
}

impl Usage {
    /// All input tokens, cached or not.
    pub fn total_input(&self) -> u64 {
        self.input + self.cache_write + self.cache_read
    }
}

impl AddAssign for Usage {
    fn add_assign(&mut self, other: Usage) {
        self.input += other.input;
        self.cache_write += other.cache_write;
        self.cache_read += other.cache_read;
        self.output += other.output;
    }
}

/// What a session's transcript says so far.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionStats {
    /// Token usage, sub-agents included.
    pub usage: Usage,
    /// Directories the session worked in (Claude's cwd, which follows `cd`),
    /// least recently used first.
    pub dirs: Vec<PathBuf>,
    /// PRs the session created or edited, in order.
    pub prs: Vec<PrRef>,
    /// Branches it pushed, with the directory it pushed from, in order.
    pub pushes: Vec<(PathBuf, Push)>,
    /// Tokens in the main conversation's context as of its latest model call.
    pub context: u64,
    /// Times Claude compacted the conversation.
    pub compactions: u32,
}

impl SessionStats {
    /// Folds in an earlier session of the same worker (one it was refreshed
    /// from): its usage, directories, PRs and pushes count too; the context
    /// and compactions are the current session's alone.
    pub fn absorb_earlier(&mut self, earlier: &SessionStats) {
        self.usage += earlier.usage;
        let mut dirs = earlier.dirs.clone();
        dirs.retain(|dir| !self.dirs.contains(dir));
        dirs.append(&mut self.dirs);
        self.dirs = dirs;
        for pr in &earlier.prs {
            if !self.prs.contains(pr) {
                self.prs.insert(0, pr.clone());
            }
        }
        for push in &earlier.pushes {
            if !self.pushes.contains(push) {
                self.pushes.insert(0, push.clone());
            }
        }
    }
}

/// Reads token usage and working directories from transcripts, parsing only
/// what was appended since the last call so it can run on every dashboard
/// refresh. Activity and sub-agents are cached too, and only read again when
/// their file changed.
#[derive(Debug, Default)]
pub struct TranscriptReader {
    files: HashMap<PathBuf, FileState>,
    activities: HashMap<PathBuf, (Stamp, Activity)>,
    metas: HashMap<PathBuf, (Stamp, Option<SubagentMeta>)>,
}

/// A file's size and modification time: when both match, its contents are
/// taken as unchanged.
type Stamp = (u64, SystemTime);

fn stamp(path: &Path) -> Option<Stamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()?))
}

fn stamp_ms((_, modified): Stamp) -> i64 {
    modified
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64)
}

#[derive(Debug, Default)]
struct FileState {
    /// Bytes consumed so far (always at a line boundary).
    offset: u64,
    /// Message ids already counted: one message is written as several lines
    /// that each repeat its usage.
    seen: HashSet<String>,
    usage: Usage,
    /// Distinct working directories, least recently used first.
    dirs: Vec<PathBuf>,
    prs: Vec<PrRef>,
    pushes: Vec<(PathBuf, Push)>,
    /// `gh pr create` calls, by tool use id: their output names the new PR.
    pr_creates: HashSet<String>,
    /// `git push` calls, by tool use id.
    git_pushes: HashSet<String>,
    /// Context size as of the latest main-conversation model call.
    context: u64,
    compactions: u32,
    /// The last call stopped at [`MAX_READ`] with more to read.
    behind: bool,
}

/// Most bytes one [`TranscriptReader::session`] call reads per file, so a cold
/// start over long transcripts is spread over several calls instead of
/// blocking one for seconds.
const MAX_READ: u64 = 4 * 1024 * 1024;

impl TranscriptReader {
    /// [`read_activity`], read again only when the transcript changed.
    pub fn activity(&mut self, transcript: &Path) -> Activity {
        let Some(stamp) = stamp(transcript) else {
            return Activity::default();
        };
        if let Some((seen, activity)) = self.activities.get(transcript)
            && *seen == stamp
        {
            return activity.clone();
        }
        let activity = read_activity(transcript);
        self.activities
            .insert(transcript.to_path_buf(), (stamp, activity.clone()));
        activity
    }

    /// Sub-agents of the session whose transcript is `transcript`, oldest
    /// first. Only files that changed since the last call are read.
    pub fn subagents(&mut self, transcript: &Path) -> Vec<Subagent> {
        let Some(dir) = subagents_dir(transcript) else {
            return Vec::new();
        };
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut agents: Vec<Subagent> = entries
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                let agent_id = name.strip_suffix(".meta.json")?.strip_prefix("agent-")?;
                let meta_path = entry.path();
                let meta_stamp = stamp(&meta_path)?;
                let meta = self.meta(&meta_path, meta_stamp)?;
                let jsonl = dir.join(format!("agent-{agent_id}.jsonl"));
                let updated = stamp(&jsonl).unwrap_or(meta_stamp);
                Some(Subagent {
                    agent_id: agent_id.to_owned(),
                    description: meta.description,
                    agent_type: meta.agent_type,
                    finished: meta.finished,
                    updated_ms: stamp_ms(updated),
                    last_tool: self.activity(&jsonl).last_tool,
                })
            })
            .collect();
        agents.sort_by(|a, b| (a.updated_ms, &a.agent_id).cmp(&(b.updated_ms, &b.agent_id)));
        agents
    }

    fn meta(&mut self, path: &Path, stamp: Stamp) -> Option<SubagentMeta> {
        if let Some((seen, meta)) = self.metas.get(path)
            && *seen == stamp
        {
            return meta.clone();
        }
        let meta: Option<SubagentMeta> = std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok());
        self.metas.insert(path.to_path_buf(), (stamp, meta.clone()));
        meta
    }

    /// Stats of the session whose transcript is `transcript`.
    pub fn session(&mut self, transcript: &Path) -> SessionStats {
        let main = self.file(transcript);
        let mut stats = SessionStats {
            usage: main.usage,
            dirs: main.dirs.clone(),
            prs: main.prs.clone(),
            pushes: main.pushes.clone(),
            context: main.context,
            compactions: main.compactions,
        };
        if let Some(entries) = subagents_dir(transcript).and_then(|dir| std::fs::read_dir(dir).ok())
        {
            for entry in entries.filter_map(|entry| entry.ok()) {
                let path = entry.path();
                if path.extension().is_some_and(|ext| ext == "jsonl") {
                    stats.usage += self.file(&path).usage;
                }
            }
        }
        stats
    }

    /// Whether some transcript still has unread lines beyond what one call
    /// reads (4 MB): call [`TranscriptReader::session`] again soon.
    pub fn behind(&self) -> bool {
        self.files.values().any(|state| state.behind)
    }

    fn file(&mut self, path: &Path) -> &FileState {
        let state = self.files.entry(path.to_path_buf()).or_default();
        let Ok(mut file) = File::open(path) else {
            return state;
        };
        let len = file.metadata().map(|meta| meta.len()).unwrap_or_default();
        if len < state.offset {
            // Rewritten from scratch: count again.
            *state = FileState::default();
        }
        state.behind = false;
        if len == state.offset || file.seek(SeekFrom::Start(state.offset)).is_err() {
            return state;
        }
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        let mut consumed = 0;
        loop {
            line.clear();
            let Ok(read) = reader.read_until(b'\n', &mut line) else {
                break;
            };
            // EOF, or a partly written last line left for the next call.
            if read == 0 || line.last() != Some(&b'\n') {
                break;
            }
            consumed += read as u64;
            state.absorb(&String::from_utf8_lossy(&line[..read - 1]));
            if consumed >= MAX_READ {
                state.behind = true;
                break;
            }
        }
        state.offset += consumed;
        state
    }
}

impl FileState {
    /// Counts one transcript line.
    fn absorb(&mut self, line: &str) {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            return;
        };
        if let Some(cwd) = entry["cwd"].as_str().map(PathBuf::from)
            && self.dirs.last() != Some(&cwd)
        {
            self.dirs.retain(|dir| *dir != cwd);
            self.dirs.push(cwd);
        }
        self.note_git(&entry);
        if is_compaction(&entry) {
            self.compactions += 1;
        }
        let message = &entry["message"];
        let usage = &message["usage"];
        if entry["type"] != "assistant" || !usage.is_object() {
            return;
        }
        if entry["isSidechain"] != true {
            self.context = context_size(usage);
        }
        if let Some(id) = message["id"].as_str()
            && !self.seen.insert(id.to_owned())
        {
            return;
        }
        let count = |key: &str| usage[key].as_u64().unwrap_or_default();
        self.usage += Usage {
            input: count("input_tokens"),
            cache_write: count("cache_creation_input_tokens"),
            cache_read: count("cache_read_input_tokens"),
            output: count("output_tokens"),
        };
    }

    /// Records PRs and pushes from one transcript entry. Claude Code tags git
    /// tool results with `toolUseResult.gitOperation`; the command output is
    /// parsed too, for the push's remote and for older Claude versions.
    fn note_git(&mut self, entry: &Value) {
        let items = entry["message"]["content"].as_array().into_iter().flatten();
        if entry["type"] == "assistant" {
            for item in items {
                let (Some(id), Some(command)) =
                    (item["id"].as_str(), item["input"]["command"].as_str())
                else {
                    continue;
                };
                // Only these commands' output is the agent's own: `gh pr view`
                // or `cat`ing a doc can print anybody's PR URLs.
                if command.contains("gh pr create") {
                    self.pr_creates.insert(id.to_owned());
                }
                if command.contains("git push") {
                    self.git_pushes.insert(id.to_owned());
                }
            }
            return;
        }
        let operation = &entry["toolUseResult"]["gitOperation"];
        let called = |calls: &HashSet<String>| {
            entry["message"]["content"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|item| {
                    item["tool_use_id"]
                        .as_str()
                        .is_some_and(|id| calls.contains(id))
                })
        };
        let (created, pushed) = (called(&self.pr_creates), called(&self.git_pushes));
        if !created && !pushed && operation.is_null() {
            return;
        }
        let cwd = entry["cwd"].as_str().map(PathBuf::from).unwrap_or_default();
        let output = tool_output(entry);
        let mut prs: Vec<PrRef> = operation["pr"]["url"]
            .as_str()
            .and_then(PrRef::parse)
            .into_iter()
            .collect();
        if created {
            prs.extend(pr::pr_urls(&output));
        }
        let mut pushes = if pushed {
            pr::pushes(&output)
        } else {
            Vec::new()
        };
        // Claude's branch can carry trailing output (`name\n<sha>`).
        if let Some(branch) = operation["push"]["branch"]
            .as_str()
            .and_then(|branch| branch.split_whitespace().next())
        {
            pushes.push(Push {
                repo: None,
                branch: branch.to_owned(),
            });
        }
        for found in prs {
            if !self.prs.contains(&found) {
                self.prs.push(found);
            }
        }
        for push in pushes {
            self.add_push(&cwd, push);
        }
    }
}

impl FileState {
    /// Adds a push unless already known; one with a known remote replaces the
    /// same branch recorded without one.
    fn add_push(&mut self, cwd: &Path, push: Push) {
        let same = |(dir, known): &(PathBuf, Push)| dir == cwd && known.branch == push.branch;
        match self.pushes.iter().position(same) {
            Some(i) if self.pushes[i].1.repo.is_none() && push.repo.is_some() => {
                self.pushes[i].1.repo = push.repo;
            }
            Some(_) => {}
            None => self.pushes.push((cwd.to_path_buf(), push)),
        }
    }
}

/// Text of a tool result entry: its content plus captured stdout/stderr.
fn tool_output(entry: &Value) -> String {
    let mut text = String::new();
    for item in entry["message"]["content"].as_array().into_iter().flatten() {
        match &item["content"] {
            Value::String(s) => text.push_str(s),
            Value::Array(parts) => {
                for part in parts {
                    text.push_str(part["text"].as_str().unwrap_or_default());
                    text.push('\n');
                }
            }
            _ => {}
        }
        text.push('\n');
    }
    for stream in ["stdout", "stderr"] {
        if let Some(s) = entry["toolUseResult"][stream].as_str() {
            text.push_str(s);
            text.push('\n');
        }
    }
    text
}

/// Tokens a model call's context held: its whole input (cached or not) plus
/// what it wrote, which the next call carries.
fn context_size(usage: &Value) -> u64 {
    [
        "input_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
        "output_tokens",
    ]
    .iter()
    .map(|key| usage[*key].as_u64().unwrap_or_default())
    .sum()
}

/// Claude Code marks where it compacted a conversation with a
/// `compact_boundary` system entry.
fn is_compaction(entry: &Value) -> bool {
    entry["type"] == "system" && entry["subtype"] == "compact_boundary"
}

/// The session's current context size, from the end of its transcript; for
/// callers (hooks) that can't keep a [`TranscriptReader`] around. `None` if
/// the tail holds no model call.
pub fn context_tokens(transcript: &Path) -> Option<u64> {
    let tail = read_tail(transcript, 512 * 1024)?;
    tail.lines().rev().find_map(|line| {
        let entry = serde_json::from_str::<Value>(line).ok()?;
        let usage = &entry["message"]["usage"];
        (entry["type"] == "assistant" && entry["isSidechain"] != true && usage.is_object())
            .then(|| context_size(usage))
    })
}

fn subagents_dir(transcript: &Path) -> Option<PathBuf> {
    let stem = transcript.file_stem()?;
    Some(transcript.with_file_name(stem).join("subagents"))
}

fn read_tail(path: &Path, max_bytes: u64) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(max_bytes);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    // Drop the partial first line when starting mid-file.
    Some(match (start, text.find('\n')) {
        (0, _) => text,
        (_, Some(newline)) => text[newline + 1..].to_owned(),
        (_, None) => String::new(),
    })
}

fn describe_tool(item: &Value) -> String {
    let name = item["name"].as_str().unwrap_or("tool");
    let input = &item["input"];
    let detail = [
        "command",
        "file_path",
        "path",
        "pattern",
        "url",
        "query",
        "description",
    ]
    .iter()
    .find_map(|key| input[*key].as_str());
    match detail {
        Some(detail) => format!("{name}: {}", first_line(detail, 100)),
        None => name.to_owned(),
    }
}

fn first_line(text: &str, max_chars: usize) -> String {
    let line = text.lines().next().unwrap_or_default();
    if line.chars().count() <= max_chars {
        return line.to_owned();
    }
    let mut short: String = line.chars().take(max_chars).collect();
    short.push('…');
    short
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assistant(content: Value) -> String {
        json!({"type": "assistant", "message": {"content": content}}).to_string()
    }

    #[test]
    fn settings_cover_every_hook() {
        let settings = settings_json(
            Path::new("/opt/my synto"),
            Path::new("/h/.synto"),
            7,
            Path::new("/h/.synto/workers/w/notes.md"),
        );
        for (event, arg, _) in HOOKS {
            let command = settings["hooks"][event][0]["hooks"][0]["command"]
                .as_str()
                .unwrap();
            assert_eq!(
                command,
                format!("'/opt/my synto' hook {arg} --worker 7 --home /h/.synto")
            );
        }
        assert_eq!(settings["hooks"]["PostToolUse"][0]["matcher"], "*");
        assert!(settings["hooks"]["Stop"][0].get("matcher").is_none());
        // The notes file is editable, and delegating runs, without a
        // permission prompt; stopping or removing workers still asks.
        assert_eq!(
            settings["permissions"]["allow"],
            json!([
                "Read(//h/.synto/workers/w/notes.md)",
                "Edit(//h/.synto/workers/w/notes.md)",
                "Bash(synto new:*)",
                "Bash(synto wait:*)",
                "Bash(synto path:*)",
                "Bash(synto ls:*)",
                "Bash(synto show:*)",
                "Bash(synto pr add:*)",
                "Bash(synto pr ls:*)",
                "Read(//h/.synto/workers/**)"
            ])
        );
        let text = settings.to_string();
        assert!(!text.contains("synto rm") && !text.contains("synto stop"));
        assert!(is_synto_settings(&text));
    }

    fn usage_line(id: &str, input: u64, output: u64) -> String {
        json!({
            "type": "assistant",
            "message": {
                "id": id,
                "usage": {
                    "input_tokens": input,
                    "cache_creation_input_tokens": 10,
                    "cache_read_input_tokens": 100,
                    "output_tokens": output,
                },
            },
        })
        .to_string()
    }

    #[test]
    fn usage_counts_each_message_once_and_reads_incrementally() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("sid.jsonl");
        let first = usage_line("m1", 1, 5);
        // One message split over two lines, plus a non-assistant line.
        std::fs::write(
            &transcript,
            format!("{first}\n{first}\n{{\"type\":\"user\"}}\n"),
        )
        .unwrap();
        let mut reader = TranscriptReader::default();
        let usage = reader.session(&transcript).usage;
        assert_eq!(
            usage,
            Usage {
                input: 1,
                cache_write: 10,
                cache_read: 100,
                output: 5
            }
        );
        assert_eq!(usage.total_input(), 111);

        // Appended lines and sub-agents are added; a partial line waits.
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap();
        std::io::Write::write_all(
            &mut file,
            format!("{}\n{}", usage_line("m2", 2, 7), usage_line("m3", 4, 9)).as_bytes(),
        )
        .unwrap();
        let subagents = dir.path().join("sid/subagents");
        std::fs::create_dir_all(&subagents).unwrap();
        std::fs::write(
            subagents.join("agent-a.jsonl"),
            format!("{}\n", usage_line("s1", 3, 11)),
        )
        .unwrap();
        let usage = reader.session(&transcript).usage;
        assert_eq!((usage.input, usage.output), (1 + 2 + 3, 5 + 7 + 11));
    }

    #[test]
    fn tracks_context_size_and_compactions() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("sid.jsonl");
        let call = |id: &str, cache_read: u64, sidechain: bool| {
            json!({"type": "assistant", "isSidechain": sidechain, "message": {"id": id, "usage": {
                "input_tokens": 1, "cache_creation_input_tokens": 10,
                "cache_read_input_tokens": cache_read, "output_tokens": 5}}})
        };
        let compacted = json!({"type": "system", "subtype": "compact_boundary"});
        let lines = [
            call("m1", 100, false),
            call("m2", 5000, false),
            // A sub-agent's call in the main file doesn't size the main context.
            call("m3", 90000, true),
            compacted,
            call("m4", 900, false),
        ];
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        std::fs::write(&transcript, text).unwrap();

        let stats = TranscriptReader::default().session(&transcript);
        assert_eq!((stats.context, stats.compactions), (916, 1));
        assert_eq!(context_tokens(&transcript), Some(916));
        assert_eq!(context_tokens(&dir.path().join("missing.jsonl")), None);
    }

    #[test]
    fn earlier_sessions_add_usage_but_not_context() {
        let pr = |n| PrRef::parse(&format!("https://github.com/o/r/pull/{n}")).unwrap();
        let mut current = SessionStats {
            usage: Usage {
                output: 5,
                ..Default::default()
            },
            dirs: vec!["/b".into()],
            prs: vec![pr(2)],
            context: 10,
            compactions: 0,
            ..Default::default()
        };
        current.absorb_earlier(&SessionStats {
            usage: Usage {
                output: 7,
                ..Default::default()
            },
            dirs: vec!["/a".into(), "/b".into()],
            prs: vec![pr(1), pr(2)],
            context: 999,
            compactions: 3,
            ..Default::default()
        });
        assert_eq!(current.usage.output, 12);
        assert_eq!(current.dirs, [PathBuf::from("/a"), PathBuf::from("/b")]);
        assert_eq!(current.prs, [pr(1), pr(2)]);
        assert_eq!((current.context, current.compactions), (10, 0));
    }

    #[test]
    fn finds_prs_and_pushes() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("sid.jsonl");
        let call = |id: &str, command: &str| {
            json!({"type": "assistant", "message": {"content": [
                {"type": "tool_use", "id": id, "name": "Bash", "input": {"command": command}}]}})
        };
        let result = |id: &str, text: &str, operation: Value| {
            json!({"type": "user", "cwd": "/repo", "message": {"content": [
                {"type": "tool_result", "tool_use_id": id, "content": text}]},
                "toolUseResult": {"stdout": "", "stderr": "", "gitOperation": operation}})
        };
        let lines = [
            call("t1", "git push -u origin feat"),
            result(
                "t1",
                "remote: https://github.com/o/r/pull/new/feat
To github.com:o/r.git
                  * [new branch]  feat -> feat",
                json!({"push": {"branch": "feat"}}),
            ),
            call("t2", "gh pr create --fill"),
            // Older Claude: no gitOperation, the URL only in the output.
            result(
                "t2",
                "https://github.com/o/r/pull/12
",
                Value::Null,
            ),
            // Newer Claude: tagged, even for a command we didn't flag.
            call("t3", "./scripts/open-pr.sh"),
            result(
                "t3",
                "",
                json!({"pr": {"number": 13, "url": "https://github.com/o/r/pull/13", "action": "created"}}),
            ),
            // A PR merely mentioned elsewhere is not the agent's.
            call("t4", "cat notes.md"),
            result("t4", "see https://github.com/o/r/pull/99", Value::Null),
            call("t5", "gh pr view 98 --json body"),
            result(
                "t5",
                "Builds on https://github.com/o/r/pull/97",
                Value::Null,
            ),
        ];
        let text: Vec<String> = lines.iter().map(Value::to_string).collect();
        std::fs::write(&transcript, text.join("\n") + "\n").unwrap();
        let stats = TranscriptReader::default().session(&transcript);
        let numbers: Vec<i64> = stats.prs.iter().map(|pr| pr.number).collect();
        assert_eq!(numbers, [12, 13]);
        assert_eq!(
            stats.pushes,
            [(
                PathBuf::from("/repo"),
                Push {
                    repo: Some("github.com/o/r".to_owned()),
                    branch: "feat".to_owned()
                }
            )]
        );
    }

    #[test]
    fn dirs_follow_the_latest_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("sid.jsonl");
        let lines: Vec<String> = ["/a", "/a", "/b", "/a", "/c"]
            .iter()
            .map(|cwd| json!({"type": "user", "cwd": cwd}).to_string())
            .collect();
        std::fs::write(&transcript, lines.join("\n") + "\n").unwrap();
        let dirs = TranscriptReader::default().session(&transcript).dirs;
        assert_eq!(dirs, [PathBuf::from("/b"), "/a".into(), "/c".into()]);
    }

    #[test]
    fn working_follows_the_last_turn() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("sid.jsonl");
        let check = |lines: &[Value]| {
            let text: Vec<String> = lines.iter().map(Value::to_string).collect();
            std::fs::write(&transcript, text.join("\n") + "\n").unwrap();
            is_working(&transcript)
        };
        let prompt = json!({"type": "user", "message": {"content": "do it"}});
        let tool = json!({"type": "assistant", "message": {"stop_reason": "tool_use"}});
        let result = json!({"type": "user", "message": {"content": [{"type": "tool_result"}]}});
        let done = json!({"type": "assistant", "message": {"stop_reason": "end_turn"}});
        let noise = json!({"type": "last-prompt"});
        assert_eq!(check(std::slice::from_ref(&noise)), None);
        assert_eq!(check(std::slice::from_ref(&prompt)), Some(true));
        assert_eq!(check(&[prompt.clone(), tool.clone()]), Some(true));
        assert_eq!(check(&[prompt.clone(), tool, result]), Some(true));
        assert_eq!(check(&[prompt.clone(), done.clone(), noise]), Some(false));
        let summary = json!({"type": "system", "subtype": "turn_duration"});
        assert_eq!(check(&[prompt.clone(), summary]), Some(false));
        let interrupted = json!({"type": "user", "message": {"content": [
            {"type": "text", "text": "[Request interrupted by user]"}]}});
        assert_eq!(check(&[prompt.clone(), interrupted]), Some(false));
        let meta = json!({"type": "user", "isMeta": true, "message": {"content": "x"}});
        assert_eq!(check(&[done, meta]), Some(false));
        assert_eq!(is_working(&dir.path().join("missing.jsonl")), None);
    }

    #[test]
    fn recognises_only_its_own_settings() {
        let ours = settings_json(
            Path::new("/bin/synto"),
            Path::new("/h"),
            1,
            Path::new("/h/w/notes.md"),
        )
        .to_string();
        assert!(is_synto_settings(&ours));
        assert!(!is_synto_settings(
            r#"{"permissions": {"allow": ["Bash"]}}"#
        ));
        assert!(!is_synto_settings(
            r#"{"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "say done"}]}]}}"#
        ));
        assert!(!is_synto_settings("not json"));
        // Permissions beyond the notes rules make it someone else's file.
        let mut broader = settings_json(
            Path::new("/bin/synto"),
            Path::new("/h"),
            1,
            Path::new("/h/w/notes.md"),
        );
        broader["permissions"] = json!({"allow": ["Bash"]});
        assert!(!is_synto_settings(&broader.to_string()));
    }

    #[test]
    fn activity_finds_latest_text_and_tool() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let lines = [
            assistant(json!([{"type": "text", "text": "old"}])),
            json!({"type": "user", "message": {"content": "hi"}}).to_string(),
            assistant(json!([
                {"type": "text", "text": "  newest text "},
                {"type": "tool_use", "name": "Bash", "input": {"command": "cargo test\nmore"}}
            ])),
            "not json".to_owned(),
        ];
        std::fs::write(&path, lines.join("\n")).unwrap();
        assert_eq!(
            read_activity(&path),
            Activity {
                last_text: Some("newest text".to_owned()),
                last_tool: Some("Bash: cargo test".to_owned()),
            }
        );
        assert_eq!(
            read_activity(&dir.path().join("missing")),
            Activity::default()
        );
    }

    #[test]
    fn lists_subagents_from_meta_files() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("abc.jsonl");
        std::fs::write(&transcript, "").unwrap();
        let sub = dir.path().join("abc/subagents");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(
            sub.join("agent-a1.meta.json"),
            r#"{"agentType":"Explore","description":"find things","finished":true,"extra":1}"#,
        )
        .unwrap();
        std::fs::write(
            sub.join("agent-a1.jsonl"),
            assistant(
                json!([{"type": "tool_use", "name": "Read", "input": {"file_path": "/x.rs"}}]),
            ),
        )
        .unwrap();
        std::fs::write(sub.join("agent-a2.meta.json"), "{}").unwrap();
        std::fs::write(sub.join("agent-bad.meta.json"), "not json").unwrap();

        let agents = TranscriptReader::default().subagents(&transcript);
        assert_eq!(agents.len(), 2);
        let a1 = agents.iter().find(|a| a.agent_id == "a1").unwrap();
        assert!(a1.finished);
        assert_eq!(a1.agent_type, "Explore");
        assert_eq!(a1.last_tool.as_deref(), Some("Read: /x.rs"));
        let a2 = agents.iter().find(|a| a.agent_id == "a2").unwrap();
        assert!(!a2.finished);
        assert!(a2.updated_ms > 0, "falls back to the meta file's mtime");
    }

    #[test]
    fn long_transcripts_are_read_in_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long.jsonl");
        let filler = "x".repeat(10_000);
        let mut text = String::new();
        let mut messages = 0;
        while text.len() < 2 * MAX_READ as usize + 1000 {
            text.push_str(
                &json!({"type": "assistant", "message": {
                    "id": format!("m{messages}"), "usage": {"output_tokens": 1},
                    "content": [{"type": "text", "text": filler}]}})
                .to_string(),
            );
            text.push('\n');
            messages += 1;
        }
        std::fs::write(&path, text).unwrap();

        let mut reader = TranscriptReader::default();
        let first = reader.session(&path).usage.output;
        assert!(reader.behind());
        assert!(0 < first && first < messages);
        let mut calls = 1;
        while reader.behind() {
            reader.session(&path);
            calls += 1;
        }
        assert_eq!(calls, 3);
        assert_eq!(reader.session(&path).usage.output, messages);
    }
}
