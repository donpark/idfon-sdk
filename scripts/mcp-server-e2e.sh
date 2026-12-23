#!/bin/sh
set -eu

# idfon as an MCP server: `idfon mcp server` speaks MCP over stdio and serves
# the CLI commands on its list as tools; those that change who can reach the
# user are not. Consent stays with the daemon: sending to an
# ungranted peer comes back as a tool error (with the CLI's hint), sending to
# a granted peer delivers. Files go out only from the files folder, or after
# an Allow on the phone (a third daemon here), and are saved only in it.

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
. "$root/scripts/lib/core.sh"
idfon_local_relay
cd "$root"

  core_cargo build --release -p iroh-c-ffi
core_cargo build --release -p idfond && cargo build --release -p idfon-cli
codesign --force -s - "$core_target"/release/libiroh_c_ffi.dylib "$core_target"/release/idfond

work=$(mktemp -d /tmp/idfon-mcp-server.XXXXXX)
mkdir -p "$work/files"
printf 'hello blob\n' >"$work/files/blob.txt"
printf 'a private file\n' >"$work/private.txt"
# Its own settings, never the user's: the files folder and who approves.
export IDFON_HOME="$work/home" IDFON_MCP_FILES_DIR="$work/files"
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
P="$work/p.sock"
Q() { "$NUF" --socket "$1" "${@:2}"; }

mkdir -p "$work/a" "$work/b" "$work/p"
"$core_target/release/idfond" --socket "$A" --data-dir "$work/a" >"$work/a.log" 2>&1 &
pids="$pids $!"
"$core_target/release/idfond" --socket "$B" --data-dir "$work/b" >"$work/b.log" 2>&1 &
pids="$pids $!"
"$core_target/release/idfond" --socket "$P" --data-dir "$work/p" >"$work/p.log" 2>&1 &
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
wait_ready "$P" P

A_EP=$(Q "$A" status --json | jq -r .result.identity.endpoint_id)
A_SET=$(Q "$A" status --json | jq -r .result.identity.device_set)
A_PID=$(Q "$A" status --json | jq -r .result.identity.public_key)
A_ADDR=$(Q "$A" status --json | jq -r '.result.ticket | implode')
B_EP=$(Q "$B" status --json | jq -r .result.identity.endpoint_id)
B_SET=$(Q "$B" status --json | jq -r .result.identity.device_set)
B_PID=$(Q "$B" status --json | jq -r .result.identity.public_key)
B_ADDR=$(Q "$B" status --json | jq -r '.result.ticket | implode')
P_EP=$(Q "$P" status --json | jq -r .result.identity.endpoint_id)
P_SET=$(Q "$P" status --json | jq -r .result.identity.device_set)
P_PID=$(Q "$P" status --json | jq -r .result.identity.public_key)
P_ADDR=$(Q "$P" status --json | jq -r '.result.ticket | implode')

Q "$A" peer add "$B_PID" --name bob --endpoint-id "$B_EP" --device-set "$B_SET" --endpoint-addr "$B_ADDR" --json >/dev/null
Q "$B" peer add "$A_PID" --name alice --endpoint-id "$A_EP" --device-set "$A_SET" --endpoint-addr "$A_ADDR" --json >/dev/null
# The user's phone: it approves files from outside the folder. A name is
# saved as the id behind it.
Q "$A" peer add "$P_PID" --name phone --endpoint-id "$P_EP" --device-set "$P_SET" --endpoint-addr "$P_ADDR" --json >/dev/null
Q "$P" peer add "$A_PID" --name mac --endpoint-id "$A_EP" --device-set "$A_SET" --endpoint-addr "$A_ADDR" --json >/dev/null
Q "$A" config set ask.peer phone 2>&1 | grep -q "idfon access grant $P_PID" \
  || { echo "FAIL: config set ask.peer says nothing of a phone it can't message" >&2; exit 1; }
Q "$A" access grant phone --json >/dev/null
Q "$P" access grant mac --json >/dev/null
Q "$A" config set ask.peer phone 2>&1 | grep -q "access grant" \
  && { echo "FAIL: config set ask.peer still asks for a grant" >&2; exit 1; }
grep -q "$P_PID" "$IDFON_HOME/config.toml" || { echo "FAIL: ask.peer is not kept by id" >&2; exit 1; }
# carol is known but never granted, so the adapter must surface a denial.
CAROL="1111111111111111111111111111111111111111111111111111111111111111"
Q "$A" peer add "$CAROL" --name carol --endpoint-id "$CAROL" --endpoint-addr "{\"id\":\"$CAROL\"}" --json >/dev/null

Q "$A" access allow --subject "$B_PID" --capability message.send --json >/dev/null
Q "$B" access allow --subject "$A_PID" --capability message.receive --json >/dev/null

if ! python3 "$root/scripts/mcp-fixture.py" drive-server "$NUF" "$A" "$P" "$work/files" "$work/private.txt"; then
  echo "FAIL: MCP client calls against idfon mcp server" >&2
  echo "--- A log ---" >&2; tail -20 "$work/a.log" >&2
  echo "--- B log ---" >&2; tail -20 "$work/b.log" >&2
  exit 1
fi

for _ in $(seq 1 100); do
  if Q "$B" events --json | jq -e '[.result.events[].data.text] | index("hi from mcp")' >/dev/null; then
    echo "PASS: idfon mcp server (discover, tools from the CLI, put, file limits, grant-gated send, cancelled calls, initialize)"
    exit 0
  fi
  sleep 0.1
done
echo "FAIL: peer B never received the adapter's message" >&2
exit 1