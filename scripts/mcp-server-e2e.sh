#!/bin/sh
set -eu

# idfon as an MCP server: `idfon mcp server` speaks MCP over stdio and serves
# every CLI command as a tool. Consent stays with the daemon: sending to an
# ungranted peer comes back as a tool error (with the CLI's hint), sending to
# a granted peer delivers.

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
. "$root/scripts/lib/core.sh"
idfon_local_relay
cd "$root"

  core_cargo build --release -p iroh-c-ffi
core_cargo build --release -p idfond && cargo build --release -p idfon-cli
codesign --force -s - "$core_target"/release/libiroh_c_ffi.dylib "$core_target"/release/idfond

work=$(mktemp -d /tmp/idfon-mcp-server.XXXXXX)
printf 'hello blob\n' >"$work/blob.txt"
pids=""
cleanup() {
  if [ -n "$pids" ]; then
    kill $pids 2>/dev/null || true
    wait $pids 2>/dev/null || true
  fi
  rm -rf "$work"
}
trap cleanup EXIT

NUF="$core_target/release/idfon"
A="$work/a.sock"
B="$work/b.sock"
Q() { "$NUF" --socket "$1" "${@:2}"; }

mkdir -p "$work/a" "$work/b"
"$core_target/release/idfond" --socket "$A" --data-dir "$work/a" >"$work/a.log" 2>&1 &
pids="$pids $!"
"$core_target/release/idfond" --socket "$B" --data-dir "$work/b" >"$work/b.log" 2>&1 &
pids="$pids $!"

wait_ready() {
  for _ in $(seq 1 150); do
    "$NUF" --socket "$1" status --json >/dev/null 2>&1 && return 0
    sleep 0.1
  done
  echo "FAIL: daemon $2 not ready" >&2
  return 1
}
wait_ready "$A" A
wait_ready "$B" B

A_EP=$(Q "$A" status --json | jq -r .result.identity.endpoint_id)
A_SET=$(Q "$A" status --json | jq -r .result.identity.device_set)
A_PID=$(Q "$A" status --json | jq -r .result.identity.public_key)
A_ADDR=$(Q "$A" status --json | jq -r '.result.ticket | implode')
B_EP=$(Q "$B" status --json | jq -r .result.identity.endpoint_id)
B_SET=$(Q "$B" status --json | jq -r .result.identity.device_set)
B_PID=$(Q "$B" status --json | jq -r .result.identity.public_key)
B_ADDR=$(Q "$B" status --json | jq -r '.result.ticket | implode')

Q "$A" peer add "$B_PID" --name bob --endpoint-id "$B_EP" --device-set "$B_SET" --endpoint-addr "$B_ADDR" --json >/dev/null
Q "$B" peer add "$A_PID" --name alice --endpoint-id "$A_EP" --device-set "$A_SET" --endpoint-addr "$A_ADDR" --json >/dev/null
# carol is known but never granted, so the adapter must surface a denial.
CAROL="1111111111111111111111111111111111111111111111111111111111111111"
Q "$A" peer add "$CAROL" --name carol --endpoint-id "$CAROL" --endpoint-addr "{\"id\":\"$CAROL\"}" --json >/dev/null

Q "$A" access allow --subject "$B_PID" --capability message.send --json >/dev/null
Q "$B" access allow --subject "$A_PID" --capability message.receive --json >/dev/null

if ! python3 "$root/scripts/mcp-fixture.py" drive-server "$NUF" "$A" "$work/blob.txt"; then
  echo "FAIL: MCP client calls against idfon mcp server" >&2
  echo "--- A log ---" >&2; tail -20 "$work/a.log" >&2
  echo "--- B log ---" >&2; tail -20 "$work/b.log" >&2
  exit 1
fi

for _ in $(seq 1 100); do
  if Q "$B" events --json | jq -e '[.result.events[].data.text] | index("hi from mcp")' >/dev/null; then
    echo "PASS: idfon mcp server (discover, tools from the CLI, put, grant-gated send, initialize)"
    exit 0
  fi
  sleep 0.1
done
echo "FAIL: peer B never received the adapter's message" >&2
exit 1