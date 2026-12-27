#!/bin/sh
# Dashboard performance: runs the dashboard with SYNTO_TRACE=1 against N fake
# Claude workers (each with a synthetic transcript of MB megabytes, the first
# with 20 sub-agents) on a private tmux server, then summarizes trace.log.
#
#   ./scripts/perf.sh [WORKERS] [MB] [SECONDS]
#
# It also times how long a hook takes to show on the dashboard. SYNTO_BIN runs
# another synto binary (e.g. an older build, to compare). PERF_ATTACH=1
# attaches a client (through `script`), so the dashboard is on screen rather
# than hidden.
set -eu

WORKERS=${1:-40}
MB=${2:-5}
SECONDS_=${3:-15}
ROOT=$(mktemp -d "${TMPDIR:-/tmp}/synto-perf.XXXXXX")
SOCKET="synto-perf-$$"
export SYNTO_HOME="$ROOT/home"
export SHELL=/bin/sh
S=${SYNTO_BIN:-"$(cd "$(dirname "$0")/.." && pwd)/target/release/synto"}
cleanup() { tmux -L "$SOCKET" kill-server 2>/dev/null || true; rm -rf "$ROOT"; }
trap cleanup EXIT

cargo build -q --release -p synto
mkdir -p "$SYNTO_HOME" "$ROOT/transcripts"
"$S" agents >/dev/null
printf '\n' >> "$SYNTO_HOME/config.toml"
sed -i.bak "s/^# socket = \"synto\"/socket = \"$SOCKET\"/" "$SYNTO_HOME/config.toml"
sed -i.bak "s/^max_running = .*/max_running = 1000/" "$SYNTO_HOME/config.toml"

# One synthetic transcript, linked once per worker (the dashboard keys its
# caches by path, so each link is parsed on its own).
python3 -I - "$ROOT/transcripts/base.jsonl" "$MB" <<'PY'
import json, sys
path, mb = sys.argv[1], int(sys.argv[2])
out = "x" * 4000
with open(path, "w") as f:
    i = 0
    while f.tell() < mb * 1024 * 1024:
        f.write(json.dumps({"type": "assistant", "cwd": "/nonexistent/repo", "message": {
            "id": f"m{i}", "role": "assistant", "stop_reason": "tool_use",
            "content": [{"type": "text", "text": f"step {i}"},
                        {"type": "tool_use", "id": f"t{i}", "name": "Bash",
                         "input": {"command": "cargo test"}}],
            "usage": {"input_tokens": 10, "cache_creation_input_tokens": 500,
                      "cache_read_input_tokens": 90000, "output_tokens": 300}}}) + "\n")
        f.write(json.dumps({"type": "user", "cwd": "/nonexistent/repo", "message": {
            "role": "user", "content": [{"type": "tool_result", "tool_use_id": f"t{i}",
                                         "content": out}]}}) + "\n")
        i += 1
PY

# Fake claude: reports its transcript through the SessionStart hook, then
# keeps its screen changing like a working agent.
cat > "$ROOT/fakeclaude" <<'SH2'
#!/bin/sh
settings=""
while [ $# -gt 0 ]; do case "$1" in --settings) settings=$2; shift 2;; *) shift;; esac; done
cmd=$(python3 -I -c "import json,sys; print(json.load(open(sys.argv[1]))['hooks']['SessionStart'][0]['hooks'][0]['command'])" "$settings")
printf '{"session_id":"s%s","transcript_path":"%s"}' "$SYNTO_WORKER" "$PERF_TRANSCRIPTS/w$SYNTO_WORKER.jsonl" | sh -c "$cmd"
while :; do date; sleep 0.5; done
SH2
chmod +x "$ROOT/fakeclaude"
printf '[agents.fake]\nkind = "claude"\ncommand = "%s"\nsession_id = false\nsystem_prompt = false\n' \
    "$ROOT/fakeclaude" >> "$SYNTO_HOME/config.toml"
export PERF_TRANSCRIPTS="$ROOT/transcripts"

i=1
while [ $i -le "$WORKERS" ]; do
    ln -s base.jsonl "$ROOT/transcripts/w$i.jsonl"
    i=$((i + 1))
done
# Worker 1 (selected at start) has 20 sub-agents of 1 MB each.
mkdir -p "$ROOT/transcripts/w1/subagents"
head -c 1048576 "$ROOT/transcripts/base.jsonl" > "$ROOT/transcripts/sub.jsonl"
i=0
while [ $i -lt 20 ]; do
    ln -s ../../sub.jsonl "$ROOT/transcripts/w1/subagents/agent-a$i.jsonl"
    printf '{"description":"sub %s","agentType":"general"}' $i > "$ROOT/transcripts/w1/subagents/agent-a$i.meta.json"
    i=$((i + 1))
done

i=1
while [ $i -le "$WORKERS" ]; do
    "$S" new "perf worker $i" -a fake >/dev/null 2>&1
    i=$((i + 1))
done

# The dashboard, traced, on the workers' session (the only one), in a tmux
# session of its own on the same server, as `synto attach` would start it.
DASH="=perf-dash:"
tmux -L "$SOCKET" new-session -d -s perf-dash -x 200 -y 50 \
    "SYNTO_TRACE=1 SYNTO_HOME=$SYNTO_HOME $S dashboard --tmux perf-dash --session 0"
if [ "${PERF_ATTACH:-0}" = 1 ]; then
    script -qfc "stty cols 200 rows 50; tmux -L $SOCKET attach -t $DASH" /dev/null >/dev/null 2>&1 &
fi
# CPU the dashboard uses while agents work (its tmux and git children
# included), sampled after the cold start.
sleep 2
pid=$(tmux -L "$SOCKET" list-panes -t "$DASH" -F '#{pane_pid}')
for child in $(pgrep -P "$pid" || true); do pid=$child; done
ticks() { awk '{ print $14 + $15 + $16 + $17 }' "/proc/$pid/stat" 2>/dev/null || echo 0; }
before=$(ticks)
sleep "$SECONDS_"
after=$(ticks)
hz=$(getconf CLK_TCK)
echo "dashboard CPU over ${SECONDS_}s: $(awk -v t=$((after - before)) -v hz="$hz" -v s="$SECONDS_" 'BEGIN { printf "%.1f%%", 100 * t / hz / s }')"

# Status latency: fire a prompt hook (idle -> running) and time until the
# dashboard draws the worker as running.
now_ms() { date +%s%3N; }
row() { tmux -L "$SOCKET" capture-pane -p -t "$DASH" | grep -E "perf worker $1( |$)" || true; }
latencies=""
for w in 3 5 7 9 11; do
    [ "$w" -le "$WORKERS" ] || continue
    printf '{}' | "$S" hook prompt --worker "$w" --home "$SYNTO_HOME"
    start=$(now_ms)
    while ! row "$w" | grep -q "●"; do
        [ $(($(now_ms) - start)) -gt 3000 ] && break
        sleep 0.005
    done
    latencies="$latencies $(($(now_ms) - start))"
    sleep 0.3
done
echo "hook -> dashboard (ms):$latencies"

echo "$WORKERS workers x $MB MB transcripts, ${SECONDS_}s (times in ms; first line is the cold start)"
[ -f "$SYNTO_HOME/trace.log" ] || exit 0
[ -n "${PERF_KEEP_TRACE:-}" ] && cp "$SYNTO_HOME/trace.log" "$PERF_KEEP_TRACE"
head -1 "$SYNTO_HOME/trace.log"
awk '
NR > 1 {
    n[$1]++
    for (i = 2; i <= NF; i++) {
        split($i, kv, "=")
        key = $1 " " kv[1]
        if (!(key in sum)) order[++k] = key
        sum[key] += kv[2]
        if (kv[2] > max[key]) max[key] = kv[2]
    }
}
END {
    for (i = 1; i <= k; i++) {
        split(order[i], parts, " ")
        printf "%-28s n=%-4d avg=%8.2f  max=%8.2f\n", order[i], n[parts[1]], sum[order[i]] / n[parts[1]], max[order[i]]
    }
}' "$SYNTO_HOME/trace.log"
