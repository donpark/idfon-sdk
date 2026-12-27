#!/bin/sh
# Group-call signaling acceptance.
#
# Three real daemons share a room. Each joins the room's call in turn; every
# one must end up in one session with the other two on its roster. Then one
# leaves (the others drop it), and the last two leave (the session ends
# everywhere). Then the group's shared policies: `close=never`, set by one
# member, keeps open a call another started and left; and someone whose join
# names a policy this build doesn't know is not in the call, and is said to
# need our update. Signaling only: the tickets are placeholders, no media.
#
#   scripts/room-call-e2e.sh
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
. "$root/scripts/lib/core.sh"
idfon_local_relay
cd "$root"

pnpm cli build

work=$(mktemp -d /tmp/idfon-room-call.XXXXXX)
pids=""
cleanup() {
  for pid in $pids; do kill "$pid" 2>/dev/null || true; done
  [ -n "$pids" ] && wait $pids 2>/dev/null || true
  pkill -f "idfond --socket $work/" 2>/dev/null || true
  rm -rf "$work"
}
trap cleanup EXIT

NUF="$core_target/release/idfon"
ROOM="r_$(printf '%032d' 7)"

for who in a b c; do
  mkdir -p "$work/$who"
  "$core_target"/release/idfond --socket "$work/$who/idfond.sock" --data-dir "$work/$who" \
    >"$work/$who.log" 2>&1 &
  pids="$pids $!"
done

sock() { printf '%s' "$work/$1/idfond.sock"; }

for who in a b c; do
  for _ in $(seq 1 150); do
    if "$NUF" --socket "$(sock "$who")" status --json >/dev/null 2>&1; then break; fi
    sleep 0.1
  done
done

identity_field() {
  "$NUF" --socket "$(sock "$1")" status --json | jq -r ".result.identity.$2"
}

A_PID=$(identity_field a public_key); A_EID=$(identity_field a endpoint_id); A_SET=$(identity_field a device_set); A_ADDR=$($NUF --socket "$(sock a)" status --json | jq -r '.result.ticket | implode')
B_PID=$(identity_field b public_key); B_EID=$(identity_field b endpoint_id); B_SET=$(identity_field b device_set); B_ADDR=$($NUF --socket "$(sock b)" status --json | jq -r '.result.ticket | implode')
C_PID=$(identity_field c public_key); C_EID=$(identity_field c endpoint_id); C_SET=$(identity_field c device_set); C_ADDR=$($NUF --socket "$(sock c)" status --json | jq -r '.result.ticket | implode')

# Add the other two peers on every daemon and grant both directions. This is the
# ordinary peer path — nothing here is room-specific.
for entry in "a $B_PID $B_EID $B_ADDR $B_SET" "a $C_PID $C_EID $C_ADDR $C_SET" \
             "b $A_PID $A_EID $A_ADDR $A_SET" "b $C_PID $C_EID $C_ADDR $C_SET" \
             "c $A_PID $A_EID $A_ADDR $A_SET" "c $B_PID $B_EID $B_ADDR $B_SET"; do
  # shellcheck disable=SC2086
  set -- $entry
  self=$1; peer=$2; endpoint=$3; address=$4; devices=$5
  "$NUF" --socket "$(sock "$self")" peer add "$peer" --name "$peer" \
    --endpoint-id "$endpoint" --endpoint-addr "$address" --device-set "$devices" --json >/dev/null
  for capability in message.send message.receive; do
    "$NUF" --socket "$(sock "$self")" access allow --subject "$peer" \
      --capability "$capability" --json >/dev/null
  done
done


# a makes the group; b's and c's daemons take it from a's.
"$NUF" --socket "$(sock a)" room create --id "$ROOM" --name call \
  --member "$B_PID" --member "$C_PID" --json >/dev/null
for who in b c; do idfon_wait_group "$NUF" "$(sock "$who")" "$ROOM"; done

call() { "$NUF" --socket "$(sock "$1")" room call status "$ROOM" --json | jq -c "$2"; }

# wait_for WHO JQ EXPECTED: poll WHO's call status until JQ yields EXPECTED.
wait_for() {
  for _ in $(seq 1 150); do
    [ "$(call "$1" "$2")" = "$3" ] && return 0
    sleep 0.1
  done
  echo "FAIL: $1: $2 is $(call "$1" "$2"), expected $3" >&2
  exit 1
}

for who in a b c; do
  "$NUF" --socket "$(sock "$who")" room call join "$ROOM" --ticket "ilv1:$who" \
    --audio-codec liquid --json >/dev/null
  sleep 0.3
done

for who in a b c; do wait_for "$who" '.result.call.people' 3; done
session=$(call a '.result.call.call_id')
for who in b c; do wait_for "$who" '.result.call.call_id' "$session"; done
echo "ok: a, b and c are in one session ($session), three people each"

"$NUF" --socket "$(sock b)" room call leave "$ROOM" --json >/dev/null
for who in a c; do wait_for "$who" '.result.call.people' 2; done
wait_for a "[.result.call.members[].peer]" "[\"$C_PID\"]"
echo "ok: b left; a and c dropped it"

"$NUF" --socket "$(sock a)" room call leave "$ROOM" --json >/dev/null
"$NUF" --socket "$(sock c)" room call leave "$ROOM" --json >/dev/null
for who in a b c; do wait_for "$who" '.result.call.call_id' null; done
echo "ok: the last two left; the session ended everywhere"

# close VALUE WHO: WHO sets it for the group; wait until everyone has it.
close() {
  "$NUF" --socket "$(sock "$2")" rpc room.update \
    "$(jq -nc --arg room "$ROOM" --arg close "$1" '{room: $room, policies: {close: $close}}')" --json >/dev/null
  for who in a b c; do
    for _ in $(seq 1 150); do
      has=$("$NUF" --socket "$(sock "$who")" room list --json |
        jq -r --arg id "$ROOM" '.result.rooms[] | select(.id == $id) | .policies.close // ""')
      [ "$has" = "$1" ] && break
      sleep 0.1
    done
    [ "$has" = "$1" ] || { echo "FAIL: $who has close=$has, expected $1" >&2; exit 1; }
  done
}

close never a
"$NUF" --socket "$(sock c)" room call join "$ROOM" --ticket ilv1:c --json >/dev/null
for who in a b c; do wait_for "$who" '.result.call.people' 1; done
session=$(call c '.result.call.call_id')
"$NUF" --socket "$(sock c)" room call leave "$ROOM" --json >/dev/null
for who in a b c; do
  wait_for "$who" '.result.call.people' 0
  wait_for "$who" '.result.call.call_id' "$session"
done
echo "ok: with close=never, set by a, the call c started and left stays open"
close "" b
for who in a b c; do wait_for "$who" '.result.call.call_id' null; done
echo "ok: b cleared it, and the empty call ended everywhere"

"$NUF" --socket "$(sock a)" room call join "$ROOM" --ticket ilv1:a --json >/dev/null
"$NUF" --socket "$(sock b)" room send "$ROOM" --text "IDFON-LIVE/1
action=join
room=$ROOM
call_id=call-0
inc=1
seq=1
ticket=ilv1:b
needs=later" --json >/dev/null
wait_for a '.result.call.needs_update' "{\"$B_PID\":\"us\"}"
wait_for a '.result.call.people' 1
echo "ok: b's call needs a policy a doesn't know: b is not in a's call, and a is told to update"

echo "PASS: room call signaling and shared policies across three daemons"
