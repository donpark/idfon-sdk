#!/bin/sh
# Long group voice call, headless: four real daemons share a room, and four
# headless members (idfon-core crates/iroh-c-ffi/examples/group_member.rs)
# drive the apps' FFI over real iroh media, no phones. d is silent (--hz 0:
# its voice encoder pauses, as for a muted or quiet member).
#
# Every minute it samples, per member: the daemon's state size and memory,
# the member's memory, redials and stalls from the member's trace, and the
# gaps it heard in the others' tones (250 ms windows). What a long room must
# show: flat state and memory, no redials, no gaps.
#
#   MINUTES=10 scripts/group-call-soak.sh     # default 10
#   CODEC=liquid scripts/group-call-soak.sh   # default opus; liquid runs a
#                                             # stand-in model (group_member)
#   KEEP=1 scripts/group-call-soak.sh         # keep the work dir (samples.csv, traces)
#   MEMBER=<path> scripts/group-call-soak.sh  # another group_member build
set -eu
MINUTES=${MINUTES:-10}
CODEC=${CODEC:-opus}

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
. "$root/scripts/lib/core.sh"
idfon_local_relay
cd "$root"

pnpm cli build >/dev/null
if [ -z "${MEMBER:-}" ]; then
  core_cargo build --release -p iroh-c-ffi --example group_member
  MEMBER="$core_target/release/examples/group_member"
fi
NUF="$core_target/release/idfon"

work=$(mktemp -d /tmp/idfon-group-soak.XXXXXX)
pids=""
cleanup() {
  for pid in $pids; do kill "$pid" 2>/dev/null || true; done
  [ -n "$pids" ] && wait $pids 2>/dev/null || true
  pkill -f "idfond --socket $work/" 2>/dev/null || true
  if [ -n "${KEEP:-}" ]; then echo "kept $work"; else rm -rf "$work"; fi
}
trap cleanup EXIT

ROOM="r_$(printf '%032d' 11)"
WHO="a b c d"
hz_of() { case $1 in a) echo 440 ;; b) echo 660 ;; c) echo 990 ;; d) echo 0 ;; esac; }
sock() { printf '%s' "$work/$1/idfond.sock"; }
daemon_pid() { pgrep -f "idfond --socket $work/$1/idfond.sock" | head -n 1; }

for who in $WHO; do
  mkdir -p "$work/$who"
  "$core_target"/release/idfond --socket "$(sock "$who")" --data-dir "$work/$who" \
    >"$work/$who.log" 2>&1 &
  pids="$pids $!"
done
for who in $WHO; do
  for _ in $(seq 1 150); do
    if "$NUF" --socket "$(sock "$who")" status --json >/dev/null 2>&1; then break; fi
    sleep 0.1
  done
  status=$("$NUF" --socket "$(sock "$who")" status --json)
  echo "$status" | jq -r .result.identity.public_key >"$work/$who.peer"
  echo "$status" | jq -r .result.identity.endpoint_id >"$work/$who.endpoint"
  echo "$status" | jq -r .result.identity.device_set >"$work/$who.devices"
  echo "$status" | jq -r '.result.ticket | implode' >"$work/$who.addr"
done

# Everyone knows everyone, both directions granted.
for self in $WHO; do
  room_members=""
  for other in $WHO; do
    [ "$other" = "$self" ] && continue
    peer=$(cat "$work/$other.peer")
    "$NUF" --socket "$(sock "$self")" peer add "$peer" --name "$other" \
      --endpoint-id "$(cat "$work/$other.endpoint")" \
      --device-set "$(cat "$work/$other.devices")" \
      --endpoint-addr "$(cat "$work/$other.addr")" --json >/dev/null
    for capability in message.send message.receive; do
      "$NUF" --socket "$(sock "$self")" access allow --subject "$peer" \
        --capability "$capability" --json >/dev/null
    done
    room_members="$room_members --member $peer"
  done
done
# The last makes the group; the others' daemons take it from theirs.
# shellcheck disable=SC2086
"$NUF" --socket "$(sock "$self")" room create --id "$ROOM" --name soak $room_members --json >/dev/null
for who in $WHO; do idfon_wait_group "$NUF" "$(sock "$who")" "$ROOM"; done

# One deadline for all: members started a second apart end together, after
# the last sample.
until=$(( $(date +%s) + MINUTES * 60 + 10 ))
for who in $WHO; do
  expect=""
  for other in $WHO; do
    hz=$(hz_of "$other")
    [ "$other" = "$who" ] || [ "$hz" = 0 ] || expect="${expect:+$expect,}$hz"
  done
  "$MEMBER" --idfon "$NUF" --socket "$(sock "$who")" --room "$ROOM" --hz "$(hz_of "$who")" \
    --until "$until" --expect "$expect" --codec "$CODEC" --report-every 60 --log "$work/$who.trace" \
    >"$work/$who.json" 2>"$work/$who.err" &
  echo $! >"$work/$who.member"
  pids="$pids $!"
  sleep 1
done
echo "soak: 4 members (d silent), $CODEC, $MINUTES min, work $work"

rss() { ps -o rss= -p "$1" 2>/dev/null | tr -d ' ' || echo 0; }
count() { grep -c "$1" "$2" 2>/dev/null || true; }
sample() { # MINUTE
  for who in $WHO; do
    state=$(cat "$work/$who/state.json" "$work/$who/state.db" "$work/$who/state.db-wal" 2>/dev/null | wc -c | tr -d ' ')
    gaps=$(tail -n 1 "$work/$who.json" 2>/dev/null | jq -c '.gap_ms // {}' 2>/dev/null || echo '{}')
    line="$1,$who,$state,$(rss "$(daemon_pid "$who")"),$(rss "$(cat "$work/$who.member")"),$(count "retry redials" "$work/$who.trace"),$(count "subscribe stalled" "$work/$who.trace")"
    echo "$line,\"$gaps\"" >>"$work/samples.csv"
    echo "  $line $gaps"
  done
}
echo "minute,member,state_bytes,daemon_rss_kb,member_rss_kb,redials,stalls,gap_ms" >"$work/samples.csv"
minute=0
while [ "$minute" -lt "$MINUTES" ]; do
  sleep 60
  minute=$((minute + 1))
  echo "minute $minute: member state_bytes daemon_kb member_kb redials stalls gap_ms"
  sample "$minute"
done

status=0
for who in $WHO; do
  pid=$(cat "$work/$who.member")
  wait "$pid" 2>/dev/null || true
  final=$(tail -n 1 "$work/$who.json")
  if [ "$(echo "$final" | jq -r .ok 2>/dev/null)" = true ]; then
    echo "ok: $who $(echo "$final" | jq -c '{heard, gap_ms, longest_gap_ms, members_final}')"
  else
    echo "FAIL: $who $final" >&2
    sed -n '1,20p' "$work/$who.err" >&2
    status=1
  fi
done
first=$(awk -F, 'NR>1 && $1==1 {s+=$3} END {print s+0}' "$work/samples.csv")
last=$(awk -F, -v m="$MINUTES" 'NR>1 && $1==m {s+=$3} END {print s+0}' "$work/samples.csv")
redials=$(awk -F, -v m="$MINUTES" 'NR>1 && $1==m {s+=$6} END {print s+0}' "$work/samples.csv")
echo "state: $first bytes at minute 1, $last at minute $MINUTES (all four daemons)"
echo "redials over the run, all members: $redials"
exit $status
