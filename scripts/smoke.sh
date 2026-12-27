#!/bin/sh
# End-to-end smoke test against a private tmux server and a throwaway
# SYNTO_HOME: generic agent lifecycle, worktree + diff, and the Claude hook path
# (driven by a fake `claude` that fires the hooks from its --settings file).
set -eu

ROOT=$(mktemp -d "${TMPDIR:-/tmp}/synto-smoke.XXXXXX")
SOCKET="synto-smoke-$$"
export SYNTO_HOME="$ROOT/home"
# A plain shell for the private tmux server and the `shell` agent: the user's
# rc files may start another shell (e.g. fish from .bashrc), which would
# swallow the `exit 3` below.
export SHELL=/bin/sh
S="$(cd "$(dirname "$0")/.." && pwd)/target/debug/synto"
cleanup() { tmux -L "$SOCKET" kill-server 2>/dev/null || true; rm -rf "$ROOT"; }
trap cleanup EXIT
fail() {
    echo "FAIL: $*" >&2
    for pane in $(tmux -L "$SOCKET" list-panes -a -F '#{window_name}=#{pane_id}' 2>/dev/null); do
        echo "--- pane ${pane%%=*}" >&2
        tmux -L "$SOCKET" capture-pane -p -t "${pane##*=}" | grep -v '^$' | tail -5 >&2
    done
    [ -f "$SYNTO_HOME/hook.log" ] && { echo "--- hook.log" >&2; cat "$SYNTO_HOME/hook.log" >&2; }
    exit 1
}
status() { "$S" ls --json | python3 -I -c "import json,sys; print({t['handle']: t['status'] for t in json.load(sys.stdin)}.get(sys.argv[1], 'missing'))" "$1"; }

# Polls until worker $1 has status $2 (up to 10s).
expect() {
    i=0
    while [ "$(status "$1")" != "$2" ]; do
        i=$((i + 1))
        [ $i -gt 50 ] && fail "$1 should be $2, got $(status "$1")"
        sleep 0.2
    done
}

cargo build -q -p synto
mkdir -p "$SYNTO_HOME"
"$S" agents >/dev/null
printf '\n' >> "$SYNTO_HOME/config.toml"
sed -i.bak "s/^# socket = \"synto\"/socket = \"$SOCKET\"/" "$SYNTO_HOME/config.toml"

# Fake claude: records its args, then reports through the configured hooks.
cat > "$ROOT/fakeclaude" <<'SH'
#!/bin/sh
echo "$@" > "$SYNTO_OUTPUTS/args.txt"
settings=""; sid=""
while [ $# -gt 0 ]; do case "$1" in --settings) settings=$2; shift 2;; --session-id|--resume) sid=$2; shift 2;; *) shift;; esac; done
hook() { cmd=$(python3 -I -c "import json,sys; print(json.load(open(sys.argv[1]))['hooks'][sys.argv[2]][0]['hooks'][0]['command'])" "$settings" "$1"); printf '%s' "$2" | sh -c "$cmd"; }
hook SessionStart "{\"session_id\":\"$sid\"}"
hook UserPromptSubmit '{}'; sleep 1
hook Notification '{"message":"Claude needs your permission to use Bash"}'; sleep 3
hook Stop '{}'; sleep 30
SH
chmod +x "$ROOT/fakeclaude"
printf '[agents.fake]\nkind = "claude"\ncommand = "%s"\n' "$ROOT/fakeclaude" >> "$SYNTO_HOME/config.toml"

# Fake claude whose conversation is heavy (300k tokens of context) until it is
# started fresh by a refresh. It answers one typed message (the checkpoint).
cat > "$ROOT/heavyclaude" <<'SH'
#!/bin/sh
echo "$@" > "$SYNTO_OUTPUTS/args.txt"
echo launch >> "$SYNTO_OUTPUTS/launches"
settings=""; sid=""; ctx=300000
for a in "$@"; do case "$a" in *"continuing in a fresh conversation"*) ctx=1000;; esac; done
while [ $# -gt 0 ]; do case "$1" in --settings) settings=$2; shift 2;; --session-id|--resume) sid=$2; shift 2;; *) shift;; esac; done
hook() { cmd=$(python3 -I -c "import json,sys; print(json.load(open(sys.argv[1]))['hooks'][sys.argv[2]][0]['hooks'][0]['command'])" "$settings" "$1"); printf '%s' "$2" | sh -c "$cmd"; }
t="$SYNTO_OUTPUTS/$sid.jsonl"
printf '{"type":"assistant","message":{"id":"m","usage":{"input_tokens":%s}}}\n' "$ctx" > "$t"
hook SessionStart "{\"session_id\":\"$sid\",\"transcript_path\":\"$t\"}"
hook UserPromptSubmit '{}'
hook Stop "{\"transcript_path\":\"$t\"}"
read -r line
echo "$line" > "$SYNTO_OUTPUTS/checkpoint.txt"
hook UserPromptSubmit '{}'
hook Stop "{\"transcript_path\":\"$t\"}"
sleep 60
SH
chmod +x "$ROOT/heavyclaude"
printf '[agents.heavy]\nkind = "claude"\ncommand = "%s"\n' "$ROOT/heavyclaude" >> "$SYNTO_HOME/config.toml"
sed -i.bak 's/^auto = false/auto = true/' "$SYNTO_HOME/config.toml"

echo "== handles come from the prompt; workers resolve by id or handle"
h=$("$S" new "Survey HNSW on LSM" --agent shell --no-parent 2>/dev/null)
[ "$h" = survey-hnsw-on-lsm-1 ] || fail "unexpected handle $h"
"$S" show 1 --json | grep -q '"name": "Survey HNSW on LSM"' || fail "title not from prompt"
"$S" rename "$h" Index research >/dev/null
"$S" show "$h" --json | grep -q '"name": "Index research"' || fail "rename failed"
"$S" rm 1 --force

echo "== generic agent: exit code is reported"
"$S" new --handle g --agent shell --no-parent >/dev/null 2>&1
expect g running
"$S" send g 'exit 3'
expect g exited
"$S" show g --json | grep -q '"exit_code": 3' || fail "exit code 3 not recorded"
"$S" resume g >/dev/null
expect g running

echo "== worktree + diff + rm"
REPO="$ROOT/repo"
git init -q -b main "$REPO"
echo one > "$REPO/a.txt"
git -C "$REPO" add . && git -C "$REPO" -c user.email=s@s -c user.name=s commit -qm init
"$S" new --handle w --agent shell --repo "$REPO" --no-parent >/dev/null 2>&1
echo two >> "$("$S" path w)/a.txt"
"$S" diff w | grep -q '^+two' || fail "diff missing change"
"$S" rm w >/dev/null 2>&1 && fail "rm of running worker should fail"
"$S" rm w --force --delete-branch
[ "$(status w)" = missing ] || fail "w not removed"
git -C "$REPO" rev-parse -q --verify synto/w >/dev/null && fail "branch not deleted"

echo "== claude hooks drive status"
"$S" new hello --handle c --agent fake --no-parent >/dev/null 2>&1
expect c waiting
expect c idle
"$S" wait c --timeout 20 >/dev/null
grep -q -- '--session-id' "$SYNTO_HOME/workers/c/outputs/args.txt" || fail "no --session-id"
"$S" stop c
expect c killed
"$S" resume c >/dev/null
expect c waiting
grep -q -- '--resume' "$SYNTO_HOME/workers/c/outputs/args.txt" || fail "resume didn't pass --resume"
grep -q -- "--append-system-prompt" "$SYNTO_HOME/workers/c/outputs/args.txt" || fail "resume dropped synto's system prompt"

echo "== auto-refresh: a heavy worker checkpoints its notes and restarts fresh"
"$S" new --handle hv --agent heavy --no-parent "long research" >/dev/null 2>&1
old_sid=$("$S" show hv --json | python3 -I -c "import json,sys; print(json.load(sys.stdin)['session_id'])")
i=0
until [ "$(wc -l < "$SYNTO_HOME/workers/hv/outputs/launches" 2>/dev/null || echo 0)" -ge 2 ]; do
    i=$((i + 1))
    [ $i -gt 150 ] && fail "hv was not restarted by auto-refresh"
    sleep 0.2
done
grep -q "notes.md" "$SYNTO_HOME/workers/hv/outputs/checkpoint.txt" || fail "no checkpoint message"
grep -q "continuing in a fresh conversation" "$SYNTO_HOME/workers/hv/outputs/args.txt" || fail "not primed with the refresh prompt"
new_sid=$("$S" show hv --json | python3 -I -c "import json,sys; print(json.load(sys.stdin)['session_id'])")
[ "$new_sid" != "$old_sid" ] || fail "refresh kept the old session"
expect hv idle

echo "== parent/child via SYNTO_WORKER"
g_id=$("$S" show g --json | python3 -I -c "import json,sys; print(json.load(sys.stdin)['id'])")
child=$(SYNTO_WORKER=$g_id "$S" new "child work" --agent shell 2>/dev/null)
"$S" show "$child" --json | grep -q "\"parent\": $g_id" || fail "parent not inferred"

echo "== sessions: named, children follow their parent, attach checks the name"
session_of() { "$S" show "$1" --json | python3 -I -c "import json,sys; print(json.load(sys.stdin)['session'])"; }
"$S" new "side job" --handle side --agent shell --no-parent --session side >/dev/null 2>&1
[ "$(session_of side)" = side ] || fail "--session not used"
kid=$(SYNTO_WORKER=side "$S" new "side kid" --agent shell --session other 2>/dev/null)
[ "$(session_of "$kid")" = side ] || fail "child left its parent's session"
"$S" ls --session side | grep -q "session side · 2 workers" || fail "ls --session: $("$S" ls --session side)"
"$S" ls | grep -q "^session 0 " || fail "ls lacks session 0: $("$S" ls)"
out=$("$S" attach nosuch 2>&1) && fail "attach to a missing session should fail"
echo "$out" | grep -q "no session \`nosuch\`; sessions:" || fail "attach error: $out"

echo "== missing tmux gives an install hint"
out=$(PATH=/nonexistent "$S" ls 2>&1) && fail "should fail without tmux"
echo "$out" | grep -q "Install it with" || fail "no install hint: $out"

echo "smoke: all passed"
