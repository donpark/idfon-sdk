#!/bin/sh
# Group video call, end to end and headless (idfon-home docs/group-video-tiles.md,
# step 11): three real daemons share a room, and three headless members
# (idfon-core crates/iroh-c-ffi/examples/group_member.rs --video) drive the apps'
# FFI as a room call with video: each publishes the group ladder with a moving
# test pattern for a camera, reads every member's video state and the tile
# budget (one remote tile at most), and watches a member whose camera is on
# as its tile. Real media over iroh, no phones.
#
# 1. All three keep their camera on: each must show one other as a live
#    tile, on the tile level, read both others `on`, and hear both tones.
# 2. b turns its camera off mid-call: a and c must read b as off at the end,
#    show each other, and still hear b.
#
#   scripts/group-video-e2e.sh
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
. "$root/scripts/lib/core.sh"
idfon_local_relay
cd "$root"

pnpm cli build
core_cargo build --release -p iroh-c-ffi --example group_member
MEMBER="$core_target/release/examples/group_member"

work=$(mktemp -d /tmp/idfon-group-video.XXXXXX)
pids=""
cleanup() {
  for pid in $pids; do kill "$pid" 2>/dev/null || true; done
  [ -n "$pids" ] && wait $pids 2>/dev/null || true
  # The CLI can launch its own daemon for a socket that does not answer yet,
  # so stop every daemon on this run's sockets, not just the ones started here.
  pkill -f "idfond --socket $work/" 2>/dev/null || true
  if [ -n "${KEEP:-}" ]; then echo "kept $work"; else rm -rf "$work"; fi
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

# The daemon actually serving each socket (the CLI may have launched it).
daemon_pid() { pgrep -f "idfond --socket $work/$1/idfond.sock" | head -n 1; }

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


member() { # WHO HZ ARGS...
  who=$1; hz=$2; shift 2
  "$MEMBER" --idfon "$NUF" --socket "$(sock "$who")" --room "$ROOM" --hz "$hz" --video "$@" \
    >"$work/$who-$hz.json" 2>"$work/$who-$hz.err" &
}

status=0
judge() { # FILE LABEL
  if [ "$(jq -r .ok "$1" 2>/dev/null)" = true ]; then
    echo "ok: $2 $(jq -c '{heard, videos, budget_min, tiles: (.tiles | map_values({frames, size, live, rendition: .info.rendition, hardware: .info.hardware}))}' "$1")"
  else
    echo "FAIL: $2 $(cat "$1" 2>/dev/null)" >&2
    sed -n '1,40p' "${1%.json}.err" >&2
    status=1
  fi
}

# 1. Everyone's camera stays on.
member a 440 --seconds 20 --expect 660,990 --expect-video 1 --expect-video-off 0; pa=$!
sleep 1
member b 660 --seconds 19 --expect 440,990 --expect-video 1 --expect-video-off 0; pb=$!
sleep 1
member c 990 --seconds 18 --expect 440,660 --expect-video 1 --expect-video-off 0; pc=$!
wait $pa $pb $pc || true
judge "$work/a-440.json" "a shows a tile:"
judge "$work/b-660.json" "b shows a tile:"
judge "$work/c-990.json" "c shows a tile:"
sleep 2

# 2. b turns its camera off at ~8 s.
member a 440 --seconds 22 --expect 660,990 --expect-video 1 --expect-video-off 1; pa=$!
sleep 1
member b 660 --seconds 21 --camera-off-after 7 --expect 440,990 --expect-video 1; pb=$!
sleep 1
member c 990 --seconds 20 --expect 440,660 --expect-video 1 --expect-video-off 1; pc=$!
wait $pa $pb $pc || true
judge "$work/a-440.json" "after b's camera went off, a:"
judge "$work/b-660.json" "after its camera went off, b still shows a tile:"
judge "$work/c-990.json" "after b's camera went off, c:"

if [ "$status" = 0 ]; then
  echo "PASS: three headless members each showed one other as a tile on the tile level; a camera turned off read off on the others"
else
  exit 1
fi
