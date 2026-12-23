#!/bin/sh
set -eu
# The agent and its holder share a fresh secret per run (no built-in default).
export IDFON_BRIDGE_SECRET="${IDFON_BRIDGE_SECRET:-$(openssl rand -hex 16)}"

# M3 acceptance: an IDFON-DATA/1 blob ticket becomes an Eve file part and
# fetchFile resolves the ticket through the holder's blob fetch path.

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

work=$(mktemp -d /tmp/idfon-eve-e2e.XXXXXX)
pids=""
cleanup() {
  if [ -n "$pids" ]; then
    kill $pids 2>/dev/null || true
    wait $pids 2>/dev/null || true
  fi
  # `npx eve start` runs in a subshell; killing that pid leaves npm's node
  # children running. Everything this run started has its unique work
  # dir name in its command line (as /tmp or /private/tmp).
  pkill -9 -f "$(basename "$work")" 2>/dev/null || true
  rm -rf "$work"
}
trap cleanup EXIT

NUF="$core_target/release/idfon"
HOLDER="$core_target/release/eve-idfon"
free_port() {
  python3 - <<'PY'
import socket
with socket.socket() as s:
    s.bind(("127.0.0.1", 0))
    print(s.getsockname()[1])
PY
}
A="$work/a/idfond.sock"
mkdir -p "$work/a"
printf '%064d' 17 > "$work/holder.key"

"$core_target/release/idfond" --socket "$A" --data-dir "$work/a" >"$work/a.log" 2>&1 &
pids="$pids $!"
for _ in $(seq 1 150); do
  if "$NUF" --socket "$A" status --json >/dev/null 2>&1; then break; fi
  sleep 0.1
done
A_PID=$("$NUF" --socket "$A" status --json | jq -r .result.identity.public_key)
HOLDER_TICKET=$("$HOLDER" --key-file "$work/holder.key" ticket --subject "$A_PID")

# The holder posts turns to Eve and serves the bridge routes the agent calls.
bridge_port=$(free_port)
eve_port=$(free_port)
IDFON_LOG_FILE="$work/holder.log" "$HOLDER" --key-file "$work/holder.key" serve --home "$work" \
  --eve-url "http://127.0.0.1:$eve_port" --port "$bridge_port" \
  --allow "$A_PID" --blob-dir "$work/holder-blobs" >"$work/holder.ticket" 2>>"$work/holder.log" &
pids="$pids $!"
for _ in $(seq 1 150); do
  if [ -s "$work/holder.ticket" ]; then break; fi
  sleep 0.1
done
HOLDER_ADDR=$(head -n 1 "$work/holder.ticket")
HOLDER_PID=$(printf '%s' "$HOLDER_ADDR" | jq -r .id)

app="$work/app"
mkdir -p "$app"
cp -R "$root/agents/chat-echo/." "$app/"
# chat-echo already ships a current sandbox.ts.
cat > "$app/package.json" <<EOF
{
  "name": "idfon-eve-m3-fixture",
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
  npx eve start --host 127.0.0.1 --port "$eve_port" >"$work/eve.log" 2>&1
) &
pids="$pids $!"
for _ in $(seq 1 200); do
  if curl -sS -o /dev/null "http://127.0.0.1:$eve_port/idfon/turn" 2>/dev/null; then break; fi
  sleep 0.1
done

for _ in $(seq 1 150); do
  if curl -fsS "http://127.0.0.1:$bridge_port/health" >/dev/null 2>&1; then break; fi
  sleep 0.1
done

"$NUF" --socket "$A" peer add "$HOLDER_PID" --name eve-holder \
  --endpoint-id "$HOLDER_PID" --endpoint-addr "$HOLDER_ADDR" --json >/dev/null
"$NUF" --socket "$A" access allow --subject "$HOLDER_PID" \
  --capability message.send --json >/dev/null
"$NUF" --socket "$A" events --follow --type message.received >"$work/events.log" 2>&1 &
pids="$pids $!"

printf 'eve-m3-file-%s\n' "$(date +%s)" >"$work/input.txt"
blob_ticket=$("$NUF" --socket "$A" put --file "$work/input.txt")
size=$(wc -c <"$work/input.txt" | tr -d ' ')
payload=$(printf 'IDFON-DATA/1\nticket=%s\nsize=%s' "$blob_ticket" "$size")
"$NUF" --socket "$A" send "$HOLDER_PID" --text "$payload" \
  --idempotency-key eve-m3 \
  --capability-ticket "$HOLDER_TICKET" --retries 2 >"$work/send.out"

for _ in $(seq 1 300); do
  if grep -q "reply from eve: Attached file (${size} bytes)" "$work/events.log"; then break; fi
  sleep 0.1
done

grep -q "reply from eve: Attached file (${size} bytes)" "$work/events.log"
# The download is checked against the ticket's hash, so its size is enough here.
grep -q "attachment fetched.*bytes=${size}\\b" "$work/holder.log"
if grep -q "blob fetch\|HTTP 5\|holder error" "$work/holder.log"; then
  echo "FAIL: blob fetch failed" >&2
  cat "$work/holder.log" >&2
  exit 1
fi
echo "PASS: blob ticket -> Eve file part -> holder fetchFile round trip"
