#!/bin/sh
set -eu
# The agent and its bridge share a fresh secret per run (no built-in default).
export IDFON_BRIDGE_SECRET="${IDFON_BRIDGE_SECRET:-$(openssl rand -hex 16)}"

# M3 acceptance: an Eve tool stores output bytes through the holder, the
# agent returns an IDFON-DATA/1 ticket, and the peer fetches the blob.

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
. "$root/scripts/lib/core.sh"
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

work=$(mktemp -d /tmp/idfon-eve-media-out.XXXXXX)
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
A="$work/a/idfond.sock"
HOLDER_SOCK="$work/holder.sock"
mkdir -p "$work/a"
printf '%064d' 23 >"$work/holder.key"

"$core_target/release/idfond" --socket "$A" --data-dir "$work/a" >"$work/a.log" 2>&1 &
pids="$pids $!"
for _ in $(seq 1 150); do
  if "$NUF" --socket "$A" status --json >/dev/null 2>&1; then break; fi
  sleep 0.1
done
A_PID=$("$NUF" --socket "$A" status --json | jq -r .result.identity.public_key)
HOLDER_TICKET=$($HOLDER --key-file "$work/holder.key" ticket --subject "$A_PID")
"$HOLDER" --key-file "$work/holder.key" serve --socket "$HOLDER_SOCK" \
  --allow "$A_PID" --blob-dir "$work/holder-blobs" \
  >"$work/holder.ticket" 2>"$work/holder.log" &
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
cat >"$app/agent/agent.ts" <<'EOF'
import { defineAgent } from "eve";
import { mockModel } from "eve/evals";

let uploaded = false;
export default defineAgent({
  model: mockModel(({ lastUserMessage, toolResults }) => {
    const result = toolResults.find((item) => item.name === "idfon__put");
    if (result && !result.isError) {
      // The tool attached the envelope itself; the model only talks.
      return { text: "Here you go." };
    }
    if (lastUserMessage === "send file" && !uploaded) {
      uploaded = true;
      return {
        toolCalls: [{
          name: "idfon__put",
          input: { bytesBase64: "ZXZlLWZpbGUtb3V0Cg==" },
        }],
      };
    }
    return `reply from eve: ${lastUserMessage}`;
  }),
  modelContextWindowTokens: 32_768,
});
EOF
cat >"$app/package.json" <<EOF
{
  "name": "idfon-eve-m3-file-out-fixture",
  "private": true,
  "type": "module",
  "dependencies": {
    "eve": "1.0.2",
    "just-bash": "^3.4.2",
    "eve-idfon": "file:$integration"
  }
}
EOF
bridge_port=$(python3 - <<'PY'
import socket
with socket.socket() as s:
    s.bind(("127.0.0.1", 0))
    print(s.getsockname()[1])
PY
)
eve_port=$(python3 - <<'PY'
import socket
with socket.socket() as s:
    s.bind(("127.0.0.1", 0))
    print(s.getsockname()[1])
PY
)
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
node "$integration/bridge.mjs" --socket "$HOLDER_SOCK" \
  --target "http://127.0.0.1:$eve_port" --port "$bridge_port" \
  >"$work/bridge.out" 2>"$work/bridge.log" &
pids="$pids $!"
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
"$NUF" --socket "$A" send "$HOLDER_PID" --text "send file" \
  --idempotency-key eve-m3-file-out --capability-ticket "$HOLDER_TICKET" \
  --retries 2 >"$work/send.out"
for _ in $(seq 1 300); do
  if grep -q 'IDFON-DATA/1' "$work/events.log"; then break; fi
  sleep 0.1
done
grep -q 'IDFON-DATA/1' "$work/events.log"

python3 - "$work/events.log" >"$work/blob.ticket" <<'PY'
import json
import sys
for line in open(sys.argv[1]):
    try:
        text = json.loads(line)["data"]["text"]
    except (ValueError, KeyError, TypeError):
        continue
    at = text.find("IDFON-DATA/1\n")
    if at < 0:
        continue
    text = text[at:]
    for field in text.splitlines():
        if field.startswith("ticket="):
            print(field[7:])
            raise SystemExit
raise SystemExit("no blob ticket")
PY
"$NUF" --socket "$A" get "$(cat "$work/blob.ticket")" --out "$work/out.bin" >/dev/null
printf 'eve-file-out\n' >"$work/expected.bin"
cmp "$work/expected.bin" "$work/out.bin"
if grep -q "blob put\|HTTP 5\|holder error" "$work/bridge.log" "$work/holder.log"; then
  echo "FAIL: blob put failed" >&2
  cat "$work/bridge.log" "$work/holder.log" >&2
  exit 1
fi
echo "PASS: Eve idfon__put -> IDFON-DATA/1 -> peer blob fetch"
