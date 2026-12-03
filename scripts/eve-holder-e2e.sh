#!/bin/sh
set -eu

# The holder's chat backend (serve --chat-model), end to end: a real daemon
# sends signed, ticket-authorized text to the holder, the holder answers it
# through a mock OpenAI-compatible endpoint (a tiny local HTTP server below)
# and the reply comes back over idfon/message/1. Then a turn the model is still
# answering when the holder dies is answered once, by the restarted holder,
# from its history on disk.

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
. "$root/scripts/lib/core.sh"
idfon_local_relay
cd "$root"

core_cargo build --release -p iroh-c-ffi
core_cargo build --release -p idfond && cargo build --release -p idfon-cli -p eve-idfon
codesign --force -s - "$core_target"/release/libiroh_c_ffi.dylib "$core_target"/release/idfond

work=$(mktemp -d /tmp/idfon-eve-holder.XXXXXX)
pids=""
cleanup() {
  if [ -n "$pids" ]; then
    kill $pids 2>/dev/null || true
    wait $pids 2>/dev/null || true
  fi
  rm -rf "$work"
}
trap cleanup EXIT
fail() {
  echo "FAIL: $*"
  tail -20 "$work/holder.log" "$work/model.log" 2>/dev/null || true
  exit 1
}

NUF="$core_target/release/idfon"
HOLDER="$core_target/release/eve-idfon"
A="$work/a/idfond.sock"
home="$work/home"
mkdir -p "$work/a"
umask 077
openssl rand -hex 32 > "$work/holder.key"
# The chat key reaches the holder by environment only.
export HOLDER_E2E_KEY="$(openssl rand -hex 16)"
printf 'You are the holder e2e assistant.\n' > "$work/instructions.md"

# The model: records each request; answers "chat: <last user message>"; holds
# a request whose last message is "hold this" until $work/release exists.
python3 -I - "$work" >"$work/model.log" 2>&1 <<'PY' &
import json, os, sys, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

work = sys.argv[1]

class Model(BaseHTTPRequestHandler):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        record = {"path": self.path, "auth": self.headers.get("Authorization"), "body": body}
        with open(os.path.join(work, "model.jsonl"), "a") as out:
            out.write(json.dumps(record) + "\n")
        last = body["messages"][-1]["content"]
        while last == "hold this" and not os.path.exists(os.path.join(work, "release")):
            time.sleep(0.1)
        reply = json.dumps({"choices": [{"message": {"content": f"chat: {last}"}}]}).encode()
        try:
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(reply)))
            self.end_headers()
            self.wfile.write(reply)
        except OSError:
            pass  # the holder that asked is gone

server = ThreadingHTTPServer(("127.0.0.1", 0), Model)
with open(os.path.join(work, "model.port.tmp"), "w") as out:
    out.write(str(server.server_address[1]))
os.rename(os.path.join(work, "model.port.tmp"), os.path.join(work, "model.port"))
server.serve_forever()
PY
pids="$pids $!"
for _ in $(seq 1 100); do
  if [ -s "$work/model.port" ]; then break; fi
  sleep 0.1
done
model_port=$(cat "$work/model.port")

"$core_target/release/idfond" --socket "$A" --data-dir "$work/a" >"$work/a.log" 2>&1 &
pids="$pids $!"
for _ in $(seq 1 150); do
  if "$NUF" --socket "$A" status --json >/dev/null 2>&1; then break; fi
  sleep 0.1
done

A_PID=$("$NUF" --socket "$A" status --json | jq -r .result.identity.public_key)
HOLDER_TICKET=$("$HOLDER" --key-file "$work/holder.key" ticket --subject "$A_PID")
holder_pid=""
start_holder() {
  : >"$work/holder.ticket"
  IDFON_LOG_FILE="$work/holder.log" "$HOLDER" --key-file "$work/holder.key" serve --home "$home" \
    --chat-model test/model --chat-url "http://127.0.0.1:$model_port/v1" \
    --chat-api-key-env HOLDER_E2E_KEY --chat-instructions-file "$work/instructions.md" \
    --allow "$A_PID" --blob-dir "$work/blobs" >"$work/holder.ticket" 2>>"$work/holder.log" &
  holder_pid=$!
  pids="$pids $holder_pid"
  for _ in $(seq 1 150); do
    if [ -s "$work/holder.ticket" ]; then break; fi
    sleep 0.1
  done
  [ -s "$work/holder.ticket" ] || fail "holder did not start"
}
wait_for() { # pattern file [tenths]
  for _ in $(seq 1 "${3:-150}"); do
    if grep -q "$1" "$2" 2>/dev/null; then return 0; fi
    sleep 0.1
  done
  return 1
}
send() { # text key
  "$NUF" --socket "$A" send "$HOLDER_PID" --text "$1" --idempotency-key "$2" \
    --capability-ticket "$HOLDER_TICKET" --retries 2 >>"$work/send.out" || fail "send '$1' not acknowledged"
}

start_holder
HOLDER_ADDR=$(head -n 1 "$work/holder.ticket")
HOLDER_PID=$(printf '%s' "$HOLDER_ADDR" | jq -r .id)
"$NUF" --socket "$A" peer add "$HOLDER_PID" --name eve-holder \
  --endpoint-id "$HOLDER_PID" --endpoint-addr "$HOLDER_ADDR" --json >/dev/null
"$NUF" --socket "$A" access allow --subject "$HOLDER_PID" \
  --capability message.send --json >/dev/null
"$NUF" --socket "$A" events --follow --type message.received >"$work/events.log" 2>&1 &
pids="$pids $!"

# 1. A turn and its reply.
send hello holder-e2e-1
wait_for "chat: hello" "$work/events.log" || fail "no reply to hello"

# 2. A turn the model holds; the holder dies before it answers.
send "hold this" holder-e2e-2
wait_for '"hold this"' "$work/model.jsonl" || fail "the model never got the second turn"
kill "$holder_pid" 2>/dev/null || true
wait "$holder_pid" 2>/dev/null || true
grep -q '"state":"open","id":"[^"]*","text":"hold this"' "$home"/chat/*.json || fail "open turn not in the chat history"
# Acked once it was in the history: nothing left for the holder's journal.
[ -z "$(ls "$home/turns-open")" ] || fail "turn still open in the holder journal"

# 3. The restarted holder answers it from its history, once.
touch "$work/release"
start_holder
wait_for "chat: hold this" "$work/events.log" 300 || fail "the open turn was not answered after the restart"
sleep 12

python3 -I - "$work" "$home" "$HOLDER_E2E_KEY" <<'PY'
import glob, json, os, stat, sys

work, home, key = sys.argv[1:4]
requests = [json.loads(line) for line in open(os.path.join(work, "model.jsonl"))]
for request in requests:
    assert request["path"] == "/v1/chat/completions", request["path"]
    assert request["auth"] == f"Bearer {key}", "the key from the environment"
    body = request["body"]
    assert body["model"] == "test/model", body
    assert body["max_tokens"] == 500, body
    assert body["messages"][0] == {"role": "system", "content": "You are the holder e2e assistant."}, body
first, held, answered = (r["body"]["messages"] for r in requests)
assert [m["content"] for m in first[1:]] == ["hello"], first
# The held turn was asked with the first one as history, before and after the restart.
for messages in (held, answered):
    assert [m["content"] for m in messages[1:]] == ["hello", "chat: hello", "hold this"], messages
assert len(requests) == 3, f"{len(requests)} model requests"

events = open(os.path.join(work, "events.log")).read()
assert events.count("chat: hello") == 1, events
assert events.count("chat: hold this") == 1, events

# History: one owner-only file in an owner-only dir, both turns answered.
chat = os.path.join(home, "chat")
assert stat.S_IMODE(os.stat(chat).st_mode) == 0o700, oct(os.stat(chat).st_mode)
files = glob.glob(os.path.join(chat, "*.json"))
assert len(files) == 1 and not glob.glob(os.path.join(chat, "*.tmp")), os.listdir(chat)
assert stat.S_IMODE(os.stat(files[0]).st_mode) == 0o600, oct(os.stat(files[0]).st_mode)
turns = json.load(open(files[0]))["turns"]
assert [(t["state"], t["text"], t["reply"]) for t in turns] == [
    ("answered", "hello", "chat: hello"),
    ("answered", "hold this", "chat: hold this"),
], turns

# Message text is never logged.
log = open(os.path.join(work, "holder.log")).read()
assert "chat backend ready" in log, "no chat backend start in the log"
assert "hold this" not in log and "chat: hello" not in log, "message text in the holder log"
print("PASS: chat backend turns over idfon/message/1; an open turn answered once after a restart")
PY
