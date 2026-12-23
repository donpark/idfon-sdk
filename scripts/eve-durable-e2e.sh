#!/bin/sh
set -eu
# The agent and its holder share a fresh secret per run (no built-in default).
export IDFON_BRIDGE_SECRET="${IDFON_BRIDGE_SECRET:-$(openssl rand -hex 16)}"

# Durable turns (idfon-home docs/agent-hosting-plan.md, step 2): a turn sent
# while the agent's Eve server is down is acknowledged, kept in the holder's
# journal across a holder restart, delivered once Eve is up, and answered
# exactly once.

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
. "$root/scripts/lib/core.sh"
idfon_local_relay
cd "$root"

integration="$root/integrations/eve-idfon"
(
  cd "$integration"
  npm install --no-audit --no-fund --silent
  npm run build >/dev/null
)

core_cargo build --release -p iroh-c-ffi
core_cargo build --release -p idfond && cargo build --release -p idfon-cli -p eve-idfon
codesign --force -s - "$core_target"/release/libiroh_c_ffi.dylib "$core_target"/release/idfond

work=$(mktemp -d /tmp/idfon-eve-durable.XXXXXX)
pids=""
cleanup() {
  if [ -n "$pids" ]; then
    kill $pids 2>/dev/null || true
    wait $pids 2>/dev/null || true
  fi
  pkill -9 -f "$(basename "$work")" 2>/dev/null || true
  rm -rf "$work"
}
trap cleanup EXIT

free_port() {
  python3 - <<'PY'
import socket
with socket.socket() as s:
    s.bind(("127.0.0.1", 0))
    print(s.getsockname()[1])
PY
}

NUF="$core_target/release/idfon"
HOLDER="$core_target/release/eve-idfon"
A="$work/a/idfond.sock"
mkdir -p "$work/a"
openssl rand -hex 32 > "$work/holder.key"
bridge_port=$(free_port)
eve_port=$(free_port)

# The fixture agent, built up front so its server can start later on cue.
app="$work/app"
mkdir -p "$app"
cp -R "$root/agents/chat-echo/." "$app/"
cat > "$app/package.json" <<EOF
{
  "name": "idfon-eve-durable-fixture",
  "private": true,
  "type": "module",
  "dependencies": {
    "eve": "1.20.0",
    "just-bash": "^3.4.2",
    "eve-idfon": "file:$integration"
  }
}
EOF
sed -i '' "s/18766/$bridge_port/" "$app/agent/extensions/idfon.ts"
(
  cd "$app"
  npm install --no-audit --no-fund --silent
  npx eve build >"$work/eve-build.log" 2>&1
)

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
  IDFON_LOG_FILE="$work/holder.log" "$HOLDER" --key-file "$work/holder.key" serve --home "$work" \
    --eve-url "http://127.0.0.1:$eve_port" --port "$bridge_port" \
    --allow "$A_PID" --blob-dir "$work/blobs" >"$work/holder.ticket" 2>>"$work/holder.log" &
  holder_pid=$!
  pids="$pids $holder_pid"
  for _ in $(seq 1 150); do
    if [ -s "$work/holder.ticket" ]; then break; fi
    sleep 0.1
  done
  for _ in $(seq 1 150); do
    if curl -fsS "http://127.0.0.1:$bridge_port/health" >/dev/null 2>&1; then break; fi
    sleep 0.1
  done
}

# 1. Holder up (it serves the bridge itself), Eve down.
start_holder
HOLDER_ADDR=$(head -n 1 "$work/holder.ticket")
HOLDER_PID=$(printf '%s' "$HOLDER_ADDR" | jq -r .id)
"$NUF" --socket "$A" peer add "$HOLDER_PID" --name eve-holder \
  --endpoint-id "$HOLDER_PID" --endpoint-addr "$HOLDER_ADDR" --json >/dev/null
"$NUF" --socket "$A" access allow --subject "$HOLDER_PID" \
  --capability message.send --json >/dev/null
"$NUF" --socket "$A" events --follow --type message.received >"$work/events.log" 2>&1 &
pids="$pids $!"

# 2. The holder acknowledges the turn although Eve cannot take it.
"$NUF" --socket "$A" send "$HOLDER_PID" --text hello \
  --idempotency-key eve-durable \
  --capability-ticket "$HOLDER_TICKET" --retries 2 >"$work/send.out" \
  || { echo "FAIL: send not acknowledged"; cat "$work/send.out"; exit 1; }
for _ in $(seq 1 50); do
  if grep -q 'delivery failed' "$work/holder.log"; then break; fi
  sleep 0.1
done
grep -q 'delivery failed' "$work/holder.log" || { echo "FAIL: holder never tried Eve"; exit 1; }
# An Eve outage does not stop the holder.
kill -0 "$holder_pid" || { echo "FAIL: holder exited while Eve was down"; exit 1; }

# 3. Restart the holder: the open turn is in the journal.
kill "$holder_pid" 2>/dev/null || true
wait "$holder_pid" 2>/dev/null || true
grep -q 'hello' "$work"/turns-open/*.json || { echo "FAIL: open turn not journaled"; ls -la "$work/turns-open"; exit 1; }
start_holder

# 4. Eve comes up; the holder's resend reaches it.
(
  cd "$app"
  exec env -u TEST -u CI HOST=127.0.0.1 NITRO_HOST=127.0.0.1 PORT="$eve_port" NITRO_PORT="$eve_port" \
    node "$app/.output/server/index.mjs"
) >"$work/eve.log" 2>&1 &
pids="$pids $!"

for _ in $(seq 1 600); do
  if grep -q "reply from eve: hello" "$work/events.log"; then break; fi
  sleep 0.1
done
grep -q "reply from eve: hello" "$work/events.log" || {
  echo "FAIL: no reply"; tail -20 "$work/holder.log" "$work/eve.log"; exit 1;
}

# 5. Exactly once: no resend after Eve took it, one reply.
sleep 12
turns=$(grep -c "turn received" "$work/eve.log" || true)
# The message itself, not the streamed partials of it (`IDFON-CALL/1`).
replies=$(grep -c '"text":"reply from eve: hello' "$work/events.log" || true)
[ "$turns" = 1 ] || { echo "FAIL: Eve got the turn $turns times"; exit 1; }
[ "$replies" = 1 ] || { echo "FAIL: $replies replies"; exit 1; }
# The message text leaves the disk once Eve has the turn.
if grep -rq 'hello' "$work/turns-open" "$work/turns.jsonl"; then echo "FAIL: message text left on disk"; exit 1; fi
echo "PASS: turn kept across a holder restart while Eve was down, delivered and answered once"
