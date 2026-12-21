#!/bin/bash
# scripts/lib/pidfile.sh: a stale pid file never kills a stranger and never
# blocks a start; a leftover of our own is stopped. No daemon, no keys.
#
#   scripts/test-pidfile.sh
set -euo pipefail

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
. "$root/scripts/lib/pidfile.sh"
work=$(mktemp -d)
pids=()
cleanup() {
  for pid in ${pids[@]+"${pids[@]}"}; do kill "$pid" 2>/dev/null || true; done
  rm -rf "$work"
}
trap cleanup EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }
alive() { kill -0 "$1" 2>/dev/null; }

# A process that looks like ours (its command names the home) and a stranger.
mkdir -p "$work/home"
bash -c 'exec -a "fake-holder serve --home '"$work/home"' --port 1" sleep 30' &
ours=$!
sleep 30 &
stranger=$!
pids+=("$ours" "$stranger")
disown "$ours" "$stranger"  # no job notices when they are stopped
sleep 0.2
pattern="* serve --home $work/home *"

# pidfile_pid trusts only the process the file names.
echo "$ours" > "$work/home/holder.pid"
[[ "$(pidfile_pid "$work/home/holder.pid" "$pattern")" == "$ours" ]] || fail "our live holder not found"
echo "$stranger" > "$work/home/holder.pid"
! pidfile_pid "$work/home/holder.pid" "$pattern" >/dev/null || fail "a stranger passed as our holder"
# A home whose path extends ours is not ours.
! pid_runs "$ours" "* serve --home $work/hom *" || fail "a prefix home matched"

# At start: a stale file naming a stranger is removed, the stranger lives.
pidfile_clear "$work/home/holder.pid" "$pattern" 2>/dev/null
[[ ! -e "$work/home/holder.pid" ]] || fail "stale pid file kept"
alive "$stranger" || fail "the stranger was killed"
# A dead pid: removed, the start goes on.
bash -c 'exit 0' &
dead=$!
wait "$dead" || true
echo "$dead" > "$work/home/eve.pid"
pidfile_clear "$work/home/eve.pid" "*index.mjs*" 2>/dev/null
[[ ! -e "$work/home/eve.pid" ]] || fail "dead pid file kept"
# Garbage in the file: removed.
echo "not a pid" > "$work/home/live-relay.pid"
pidfile_clear "$work/home/live-relay.pid" "*" 2>/dev/null
[[ ! -e "$work/home/live-relay.pid" ]] || fail "garbage pid file kept"
# Our own leftover from an earlier run: stopped and removed.
echo "$ours" > "$work/home/holder.pid"
pidfile_clear "$work/home/holder.pid" "$pattern" 2>/dev/null
[[ ! -e "$work/home/holder.pid" ]] || fail "leftover pid file kept"
for _ in $(seq 1 50); do alive "$ours" || break; sleep 0.1; done
! alive "$ours" || fail "our leftover still runs"

# At exit: our child is stopped; a file a newer run rewrote is left alone.
sleep 30 &
child=$!
pids+=("$child")
disown "$child"
echo "99999999" > "$work/home/eve.pid"
pidfile_release "$work/home/eve.pid" "$child" "sleep 30"
for _ in $(seq 1 50); do alive "$child" || break; sleep 0.1; done
! alive "$child" || fail "our child still runs"
[[ "$(cat "$work/home/eve.pid")" == 99999999 ]] || fail "a newer run's pid file was removed"
# A child pid now running something else is not signalled.
echo "$stranger" > "$work/home/eve.pid"
pidfile_release "$work/home/eve.pid" "$stranger" "*index.mjs*"
alive "$stranger" || fail "release killed a stranger"
[[ ! -e "$work/home/eve.pid" ]] || fail "released pid file kept"
# A release whose file is already gone says nothing.
[[ -z "$(pidfile_release "$work/home/eve.pid" "$stranger" "*index.mjs*" 2>&1)" ]] || fail "release of a missing file printed"

echo "pidfile: ok"
