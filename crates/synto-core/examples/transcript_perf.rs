//! Times the transcript work the dashboard does, on synthetic Claude
//! transcripts: `cargo run --release -p synto-core --example transcript_perf
//! [MB] [SUBAGENTS]` (defaults: a 50 MB transcript with 20 sub-agents).

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::time::Instant;

use serde_json::json;
use synto_core::claude::{self, TranscriptReader};

fn main() {
    let mut args = std::env::args().skip(1);
    let mb: usize = args.next().and_then(|a| a.parse().ok()).unwrap_or(50);
    let subagents: usize = args.next().and_then(|a| a.parse().ok()).unwrap_or(20);
    let dir = tempfile::tempdir().expect("tempdir");
    let main = dir.path().join("session.jsonl");
    write_transcript(&main, mb * 1024 * 1024, "main");
    let sub_dir = dir.path().join("session").join("subagents");
    std::fs::create_dir_all(&sub_dir).expect("subagents dir");
    for i in 0..subagents {
        write_transcript(
            &sub_dir.join(format!("agent-a{i}.jsonl")),
            2 * 1024 * 1024,
            "sub",
        );
        let meta = json!({"description": format!("sub-agent {i}"), "agentType": "general"});
        std::fs::write(
            sub_dir.join(format!("agent-a{i}.meta.json")),
            meta.to_string(),
        )
        .expect("meta");
    }
    println!("transcript {mb} MB + {subagents} sub-agents x 2 MB");

    let mut reader = TranscriptReader::default();
    time("cold session stats (dashboard start)", || {
        reader.session(&main);
    });
    time("warm session stats, nothing changed", || {
        reader.session(&main);
    });
    time("selected worker activity + sub-agents", || {
        let _ = reader.activity(&main);
        let _ = reader.subagents(&main);
    });
    time("context_tokens (auto-refresh Stop hook)", || {
        claude::context_tokens(&main);
    });
}

fn time(label: &str, mut f: impl FnMut()) {
    let start = Instant::now();
    f();
    println!(
        "{:>10.2} ms  {label}",
        start.elapsed().as_secs_f64() * 1000.0
    );
}

/// Writes about `bytes` of alternating assistant (text + tool call, with
/// usage) and user (tool result) entries.
fn write_transcript(path: &Path, bytes: usize, tag: &str) {
    let mut out = BufWriter::new(File::create(path).expect("create transcript"));
    let output = "x".repeat(4000);
    let mut written = 0;
    let mut i = 0;
    while written < bytes {
        let assistant = json!({
            "type": "assistant",
            "cwd": "/work/repo",
            "sessionId": "s",
            "message": {
                "id": format!("{tag}-msg-{i}"),
                "role": "assistant",
                "stop_reason": "tool_use",
                "content": [
                    {"type": "text", "text": format!("Step {i}: running the tests again.")},
                    {"type": "tool_use", "id": format!("tu{i}"), "name": "Bash",
                     "input": {"command": "cargo test --workspace"}},
                ],
                "usage": {"input_tokens": 10, "cache_creation_input_tokens": 500,
                          "cache_read_input_tokens": 90000, "output_tokens": 300},
            },
        });
        let user = json!({
            "type": "user",
            "cwd": "/work/repo",
            "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": format!("tu{i}"), "content": output},
            ]},
            "toolUseResult": {"stdout": output, "stderr": ""},
        });
        for entry in [assistant, user] {
            let line = entry.to_string();
            written += line.len() + 1;
            writeln!(out, "{line}").expect("write");
        }
        i += 1;
    }
}
