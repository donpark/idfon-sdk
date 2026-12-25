#!/bin/sh
set -eu
# The agent and its holder share a fresh secret per run (no built-in default).
export IDFON_BRIDGE_SECRET="${IDFON_BRIDGE_SECRET:-$(openssl rand -hex 16)}"

# R1 acceptance: two idfon peers share one Eve room session and both receive
# the agent reply under the same conversation.
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
. "$root/scripts/lib/core.sh"
idfon_local_relay
cd "$root"
integration="$root/integrations/eve-idfon"

(
  cd "$integration"
  pnpm build >/dev/null
)
core_cargo build --release -p idfond && cargo build --release -p idfon-cli -p eve-idfon >/dev/null
codesign --force -s - "$core_target"/release/idfond >/dev/null

work=$(mktemp -d /tmp/idfon-eve-room-e2e.XXXXXX)
pids=""
cleanup() {
  [ -n "$pids" ] && kill $pids 2>/dev/null || true
  [ -n "$pids" ] && wait $pids 2>/dev/null || true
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
mkdir -p "$work/a" "$work/b"
printf '%064d' 17 > "$work/holder.key"

for who in a b; do
  "$core_target/release/idfond" --socket "$work/$who/idfond.sock" \
    --data-dir "$work/$who" >"$work/$who.log" 2>&1 &
  pids="$pids $!"
done
sock() { printf '%s' "$work/$1/idfond.sock"; }
for who in a b; do
  for _ in $(seq 1 150); do
    if "$NUF" --socket "$(sock "$who")" status --json >/dev/null 2>&1; then break; fi
    sleep 0.1
  done
done

A_PID=$("$NUF" --socket "$(sock a)" status --json | jq -r .result.identity.public_key)
B_PID=$("$NUF" --socket "$(sock b)" status --json | jq -r .result.identity.public_key)
A_TICKET=$("$HOLDER" --key-file "$work/holder.key" ticket --subject "$A_PID")
B_TICKET=$("$HOLDER" --key-file "$work/holder.key" ticket --subject "$B_PID")

# The holder posts turns to Eve and serves the bridge routes the agent calls.
bridge_port=$(free_port)
eve_port=$(free_port)
IDFON_LOG_FILE="$work/holder.log" "$HOLDER" --key-file "$work/holder.key" serve --home "$work" \
  --eve-url "http://127.0.0.1:$eve_port" --port "$bridge_port" \
  --allow "$A_PID" --allow "$B_PID" --blob-dir "$work/blobs" >"$work/holder.ticket" 2>>"$work/holder.log" &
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
cat > "$app/package.json" <<EOF
{
  "name": "idfon-eve-room-fixture",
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

for who in a b; do
  "$NUF" --socket "$(sock "$who")" peer add "$HOLDER_PID" --name eve-holder \
    --endpoint-id "$HOLDER_PID" --endpoint-addr "$HOLDER_ADDR" --json >/dev/null
  for capability in message.send message.receive; do
    "$NUF" --socket "$(sock "$who")" access allow --subject "$HOLDER_PID" \
      --capability "$capability" --json >/dev/null
  done
done

"$NUF" --socket "$(sock a)" events --follow --type message.received >"$work/a.events" 2>&1 &
pids="$pids $!"
"$NUF" --socket "$(sock b)" events --follow --type message.received >"$work/b.events" 2>&1 &
pids="$pids $!"
sleep 0.5

# A and B are contacts; A makes the group with B and the agent in it, and the
# daemons and the holder take it from A's (idfon-core docs/protocol.md
# "Groups"). The members share the agent's session only once they are in it.
for entry in "a b" "b a"; do
  # shellcheck disable=SC2086
  set -- $entry
  card=$("$NUF" --socket "$(sock "$2")" status --json)
  other=$(printf '%s' "$card" | jq -r .result.identity.public_key)
  "$NUF" --socket "$(sock "$1")" peer add "$other" --name "$2" \
    --endpoint-id "$(printf '%s' "$card" | jq -r .result.identity.endpoint_id)" \
    --endpoint-addr "$(printf '%s' "$card" | jq -r '.result.ticket | implode')" \
    --device-set "$(printf '%s' "$card" | jq -r .result.identity.device_set)" --json >/dev/null
  for capability in message.send message.receive; do
    "$NUF" --socket "$(sock "$1")" access allow --subject "$other" \
      --capability "$capability" --json >/dev/null
  done
done
ROOM="r_$(printf '%032d' 21)"
"$NUF" --socket "$(sock a)" room create --id "$ROOM" --name Room --member b --member eve-holder \
  --capability-ticket "eve-holder=$A_TICKET" --json >/dev/null
idfon_wait_group "$NUF" "$(sock b)" "$ROOM"
for _ in $(seq 1 250); do
  if grep -q "reply from eve: I added you" "$work/a.events" 2>/dev/null; then break; fi
  sleep 0.1
done
grep -q "reply from eve: I added you" "$work/a.events"
"$NUF" --socket "$(sock a)" send "$HOLDER_PID" --text hello-a \
  --conversation "$ROOM" --idempotency-key eve-room-a \
  --capability-ticket "$A_TICKET" --retries 2 >/dev/null
for _ in $(seq 1 250); do
  if grep -q "reply from eve: hello-a" "$work/a.events" 2>/dev/null; then break; fi
  sleep 0.1
done
"$NUF" --socket "$(sock b)" send "$HOLDER_PID" --text hello-b \
  --conversation "$ROOM" --idempotency-key eve-room-b \
  --capability-ticket "$B_TICKET" --retries 2 >/dev/null

# The reply as each peer's message events show it (the daemon's state keeps
# no message bodies since core's history cap).
got_reply() {
  grep -F "\"conversation\":\"$ROOM\"" "$work/$1.events" \
    | grep -qF '"text":"reply from eve: hello-b"'
}
for _ in $(seq 1 250); do
  if got_reply a && got_reply b; then break; fi
  sleep 0.1
done

got_reply a
got_reply b
echo "PASS: two idfon peers shared one Eve room session and both received the reply"

# B names A's own session as its conversation: B gets no part of A's chat.
say() { # <who> <text> [send args…]
  local who=$1 text=$2 ticket=$A_TICKET
  shift 2
  [ "$who" = a ] || ticket=$B_TICKET
  "$NUF" --socket "$(sock "$who")" send "$HOLDER_PID" --text "$text" "$@" \
    --idempotency-key "eve-room-$text" --capability-ticket "$ticket" --retries 2 >/dev/null
  for _ in $(seq 1 250); do
    if grep -qF "\"text\":\"reply from eve: $text\"" "$work/$who.events"; then return 0; fi
    sleep 0.1
  done
  echo "FAIL: $who got no reply to $text" >&2
  return 1
}
say a private-1
# No reply to wait for: a daemon takes no message, B's own neither, whose
# conversation is a person.
"$NUF" --socket "$(sock b)" send "$HOLDER_PID" --text hijack --conversation "$A_PID" \
  --idempotency-key eve-room-hijack --capability-ticket "$B_TICKET" --retries 2 >/dev/null
say b after-hijack
say a private-2
sleep 1
if grep -q "private-" "$work/b.events" || grep -q "hijack" "$work/a.events"; then
  echo "FAIL: a sender-chosen conversation joined another peer's session" >&2
  exit 1
fi
echo "PASS: naming another peer's session in \`conversation\` joins nothing"

# A takes B out: what B still writes in the group never reaches the agent.
"$NUF" --socket "$(sock a)" room remove "$ROOM" b --json >/dev/null
for _ in $(seq 1 150); do
  if jq -e --arg b "$B_PID" '.state.people[$b].in == false' "$work/groups/$ROOM.json" >/dev/null; then break; fi
  sleep 0.1
done
jq -e --arg b "$B_PID" '.state.people[$b].in == false' "$work/groups/$ROOM.json" >/dev/null
"$NUF" --socket "$(sock b)" send "$HOLDER_PID" --text still-here --conversation "$ROOM" \
  --idempotency-key eve-room-out --capability-ticket "$B_TICKET" >/dev/null 2>&1 || true
say a after-b --conversation "$ROOM"
if grep -q "still-here" "$work/a.events" "$work/b.events" || grep -q "after-b" "$work/b.events"; then
  echo "FAIL: someone taken out of the group still reads or writes in it" >&2
  exit 1
fi
echo "PASS: someone taken out of the group is out of the agent's too"
