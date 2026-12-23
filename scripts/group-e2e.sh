#!/bin/sh
# A group end to end, headless: four real daemons (a, b, c, d) keep one group
# in step with no server (idfon-core docs/protocol.md "Groups").
#
# Only a knows b and c, and only c knows d: everyone else meets in the group.
# 1. a makes the group: b and c find each other in it, and are heard.
# 2. a and b rename it and c adds d, all at once: four equal copies.
# 3. d is taken out while it is off, and c renames the group: d hears it when
#    it is back, and what d still sends reaches nobody.
# 4. d is added again, and heard again.
# 5. c blocks b: b's messages stop at c alone, until c unblocks.
# 6. b leaves while a is off: a hears it when it is back.
# What a calls b must never reach anyone else.
#
#   scripts/group-e2e.sh        (KEEP=1 keeps the data dirs)
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
. "$root/scripts/lib/core.sh"
idfon_local_relay
cd "$root"

pnpm cli build
work=$(mktemp -d /tmp/idfon-group.XXXXXX)
cleanup() {
  pkill -f "idfond --socket $work/" 2>/dev/null || true
  if [ -n "${KEEP:-}" ]; then echo "kept $work"; else rm -rf "$work"; fi
}
trap cleanup EXIT

NUF="$core_target/release/idfon"
ROOM="r_$(printf '%032d' 9)"
Q() { who=$1; shift; "$NUF" --socket "$work/$who/idfond.sock" "$@"; }

start() {
  mkdir -p "$work/$1"
  "$core_target"/release/idfond --socket "$work/$1/idfond.sock" --data-dir "$work/$1" >>"$work/$1.log" 2>&1 &
  for _ in $(seq 1 150); do
    if Q "$1" status --json >/dev/null 2>&1; then return; fi
    sleep 0.1
  done
  fail "$1 did not start"
}
stop() {
  pkill -f "idfond --socket $work/$1/" || true
  while pgrep -f "idfond --socket $work/$1/" >/dev/null; do sleep 0.1; done
}
fail() {
  echo "FAIL: $*" >&2
  for who in a b c d; do
    printf '%s: ' "$who" >&2
    copy "$who" >&2 || true
  done
  exit 1
}

# This daemon's copy of the group: its name, and everyone in it (itself too).
copy() {
  Q "$1" room list --json | jq -c --arg id "$ROOM" \
    '[.result.rooms[]? | select(.id == $id) | {name, people: (.members + [.me] | sort)}][0]'
}
id_of() { eval "printf '%s' \"\$ID_$1\""; }
people() { for who in "$@"; do id_of "$who"; echo; done | sort | jq -Rsc 'split("\n") | map(select(. != ""))'; }

# Waits until each of $1's daemons has the same copy, with $2's people in it.
agree() { # "a b c" "a b c"
  # shellcheck disable=SC2086
  want=$(people $2)
  for _ in $(seq 1 300); do
    first=""; same=1
    for who in $1; do
      now=$(copy "$who")
      [ -n "$first" ] || first=$now
      if [ "$now" != "$first" ] || [ "$(printf '%s' "$now" | jq -c '.people?')" != "$want" ]; then same=""; break; fi
    done
    [ -z "$same" ] || return 0
    sleep 0.1
  done
  fail "no agreement: wanted $want at $1"
}
says() { Q "$1" room send "$ROOM" --text "$2" --json >/dev/null; }
got() { Q "$1" events --type message.received 2>/dev/null | grep -Fq "$2"; }
hears() { # WHO TEXT
  for _ in $(seq 1 300); do
    if got "$1" "$2"; then return 0; fi
    sleep 0.1
  done
  fail "$1 did not hear \"$2\""
}
silent() { if got "$1" "$2"; then fail "$1 heard \"$2\""; fi; }

for who in a b c d; do start "$who"; done
for who in a b c d; do
  eval "ID_$who=$(Q "$who" status --json | jq -r .result.identity.public_key)"
done

# $1 and $2 become each other's contacts; $3 is what $1 calls $2.
meet() {
  for pair in "$1 $2 $3" "$2 $1 contact-$1"; do
    # shellcheck disable=SC2086
    set -- $pair
    card=$(Q "$2" status --json)
    Q "$1" peer add "$(id_of "$2")" --name "$3" --json \
      --endpoint-id "$(printf '%s' "$card" | jq -r .result.identity.endpoint_id)" \
      --device-set "$(printf '%s' "$card" | jq -r .result.identity.device_set)" \
      --endpoint-addr "$(printf '%s' "$card" | jq -r '.result.ticket | implode')" >/dev/null
    for capability in message.send message.receive; do
      Q "$1" access allow --subject "$(id_of "$2")" --capability "$capability" --json >/dev/null
    done
  done
}
meet a b landlord-nickname
meet a c cy
meet c d dan

Q a room create --id "$ROOM" --name crew --member "$ID_b" --member "$ID_c" --json >/dev/null
agree "a b c" "a b c"
says b "b to all"
hears a "b to all"
hears c "b to all"
echo "ok: b and c met in the group and are heard"

Q a rpc room.update "{\"room\":\"$ROOM\",\"name\":\"from a\"}" >/dev/null &
one=$!
Q b rpc room.update "{\"room\":\"$ROOM\",\"name\":\"from b\"}" >/dev/null &
two=$!
Q c room add "$ROOM" "$ID_d" >/dev/null
wait $one $two
agree "a b c d" "a b c d"
echo "ok: three changes at once, one group: $(copy d | jq -r .name)"

stop d
Q a room remove "$ROOM" "$ID_d" >/dev/null &
one=$!
Q c rpc room.update "{\"room\":\"$ROOM\",\"name\":\"without d\"}" >/dev/null
wait $one
agree "a b c" "a b c"
start d
says d "d is out" 2>/dev/null || true
for _ in $(seq 1 300); do [ "$(copy d)" != null ] || break; sleep 0.1; done
[ "$(copy d)" = null ] || fail "d was not told"
if says d "d is out for good" 2>/dev/null; then fail "d could still write"; fi
for who in a b c; do silent "$who" "d is out"; done
echo "ok: taken out while off: told when back, and heard by nobody"

Q c room add "$ROOM" "$ID_d" >/dev/null
agree "a b c d" "a b c d"
says d "d is back"
for who in a b c; do hears "$who" "d is back"; done
echo "ok: added again, and heard again"

Q c peer block "$ID_b" >/dev/null
says b "c must not hear this"
hears a "c must not hear this"
hears d "c must not hear this"
sleep 1
silent c "c must not hear this"
Q c peer unblock "$ID_b" >/dev/null
says b "c hears this"
hears c "c hears this"
echo "ok: blocked at c alone, until unblocked"

# Revoked for one person, it holds in the group, and a change of the group
# doesn't give it back.
Q c access revoke "$ID_b" message.receive | grep -q '^revoked message.receive' || fail "revoke said nothing"
Q a rpc room.update "{\"room\":\"$ROOM\",\"name\":\"after the revoke\"}" >/dev/null
agree "a b c d" "a b c d"
says b "c took this right back" 2>/dev/null || true
hears a "c took this right back"
sleep 1
silent c "c took this right back"
Q c access grant "$ID_b" message.receive >/dev/null
says b "c gave it back"
hears c "c gave it back"
echo "ok: revoked at c, kept by the group's next change, until granted again"

stop a
Q b room leave "$ROOM" --json >/dev/null
agree "c d" "a c d"
start a
agree "a c d" "a c d"
[ "$(copy b)" = null ] || fail "b still holds the group"
echo "ok: b left while a was off, and a heard it"

# Whether anything on this daemon's disk (its socket aside) names b as a does.
names_landlord() { find "$work/$1" -type f -exec cat {} + | LC_ALL=C grep -aq landlord-nickname; }
names_landlord a || fail "the search finds nothing even where the name is"
for who in b c d; do
  if names_landlord "$who"; then fail "$who has a's private name for b"; fi
done
echo "PASS: one group on four devices, and a private name stayed private"
