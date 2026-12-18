#!/bin/sh
set -eu

# End-to-end proof of the one-person invite (idfon-home
# docs/contact-sharing-ux.md 2a; idfon-core docs/protocol.md "Swap tokens")
# against a real idfon-edge and three real daemons on a local relay:
#
#   - `idfon contact invite` publishes a short link at the edge
#   - `idfon peer add <link>` resolves it, keeps the swap token, and sends
#     the greeting, which adds the adder on the inviter's side
#     (contact.swapped, the adder's name from IDFON-FROM/1)
#   - the inviter's daemon deletes the used invite at the edge
#   - a second person can't use the same link
#
# PASS requires every step.

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
. "$root/scripts/lib/core.sh"
idfon_local_relay
cd "$root"

# The daemon core is reached through the dylib, so build it first (the thin
# idfond links it).
core_cargo build --release -p iroh-c-ffi
core_cargo build --release -p idfond && cargo build --release -p idfon-cli
edge_repo="${IDFON_EDGE:-$root/../idfon-edge}"
[ -d "$edge_repo" ] || { echo "idfon-edge not found at $edge_repo (clone it beside idfon-sdk or set IDFON_EDGE)" >&2; exit 1; }
(cd "$edge_repo" && cargo build --release -p idfon-edge)
codesign --force -s - "$core_target"/release/libiroh_c_ffi.dylib "$core_target"/release/idfond

NUF="$core_target/release/idfon"
DAEMON="$core_target/release/idfond"
EDGE="$core_target/release/idfon-edge"

W=$(mktemp -d /tmp/idfon-invite-e2e.XXXXXX)
pids=""
cleanup() {
  if [ -n "$pids" ]; then kill $pids 2>/dev/null || true; fi
  rm -rf "$W"
}
trap cleanup EXIT

fail() {
  echo "FAIL: $*" >&2
  for log in "$W"/*.log; do echo "--- $log" >&2; tail -20 "$log" >&2; done
  exit 1
}

"$EDGE" --bind 127.0.0.1:0 --key-file "$W/edge.key" --links-state "$W/links.json" >"$W/edge.log" 2>&1 &
pids="$pids $!"
for _ in $(seq 1 100); do grep -q "listening on" "$W/edge.log" 2>/dev/null && break; sleep 0.1; done
E=$(sed -n 's/.*listening on [a-z]*:\/\/\([^ ]*\).*/\1/p' "$W/edge.log" | head -1)
[ -n "$E" ] || fail "edge did not start"

# Each daemon uses the edge (publish, resolve); names come from `identity rename`.
start() { # dir name
  mkdir -p "$W/$1"
  IDFON_EDGE_URL="http://$E" "$DAEMON" --socket "$W/$1/idfond.sock" --data-dir "$W/$1" >"$W/$1.log" 2>&1 &
  pids="$pids $!"
  for _ in $(seq 1 100); do "$NUF" --socket "$W/$1/idfond.sock" status --json >/dev/null 2>&1 && break; sleep 0.1; done
  "$NUF" --socket "$W/$1/idfond.sock" identity rename "$2" >/dev/null || fail "$1 daemon not ready"
}
start ann Ann
start cal Cal
start dee Dee
ANN="$W/ann/idfond.sock"
CAL="$W/cal/idfond.sock"
DEE="$W/dee/idfond.sock"

INVITE=$("$NUF" --socket "$ANN" contact invite)
case "$INVITE" in
  "http://$E/c/"*) ;;
  *) fail "contact invite printed '$INVITE'" ;;
esac
SLUG=${INVITE##*/}
curl -sS -H 'Accept: application/json' "http://$E/c/$SLUG" | jq -e '.link | contains("idfon://add/")' >/dev/null \
  || fail "the edge doesn't resolve the invite"
echo "PASS: contact invite publishes a short link"

"$NUF" --socket "$ANN" wait --type contact.swapped --timeout 60s --json >"$W/swapped.json" &
waiter=$!
sleep 0.5
added=$("$NUF" --socket "$CAL" peer add "$INVITE")
[ "$added" = "added Ann" ] || fail "peer add printed '$added'"
wait "$waiter" || fail "Ann's daemon never added Cal (no contact.swapped)"
jq -e '.. | objects | select(.via? == "link")' "$W/swapped.json" >/dev/null || fail "contact.swapped: $(cat "$W/swapped.json")"
"$NUF" --socket "$ANN" peer list --json | jq -e '[.. | objects | select(.name? == "Cal")] | length > 0' >/dev/null \
  || fail "Ann's contacts don't list Cal: $("$NUF" --socket "$ANN" peer list --json)"
echo "PASS: adding from the invite adds Cal on Ann's side, named from the greeting"

gone=""
for _ in $(seq 1 100); do
  code=$(curl -sS -o /dev/null -w '%{http_code}' -H 'Accept: application/json' "http://$E/c/$SLUG")
  [ "$code" = 404 ] && { gone=1; break; }
  sleep 0.1
done
[ -n "$gone" ] || fail "the used invite is still at the edge (HTTP $code)"
echo "PASS: Ann's daemon deleted the used invite at the edge"

if "$NUF" --socket "$DEE" peer add "$INVITE" >"$W/dee-add.txt" 2>&1; then
  fail "a second person added from a used invite: $(cat "$W/dee-add.txt")"
fi
echo "PASS: a used invite adds no one else"

echo "PASS: one-person invite end-to-end"
