#!/bin/bash
# Keeps an instance's voice relay (integrations/eve-idfon-voice/live-relay.mjs)
# running: live-voice-serve.sh starts it for backend=relay configs.
#
#   scripts/lib/live-relay-supervisor.sh HOME/
#
# The relay exits when the holder's SSE stream terminates (a caller hangup
# used to kill it: `TypeError: terminated`, 2026-11-07), and an unsupervised
# exit leaves every later call silent, so it is restarted. Its own process
# (not a subshell of the serve script) so its command line names the home
# (with the trailing slash `pnpm agent kill` looks for): a stale
# live-relay.pid is checked against it before any kill
# (scripts/lib/pidfile.sh). TERM or INT stops it and the relay with it.
#
# The bridge URL and secret and the engine config come from the environment
# (IDFON_BRIDGE_URL, IDFON_BRIDGE_SECRET, IDFON_VOICE_ENGINE), never argv.
set -uo pipefail

home=${1:?usage: live-relay-supervisor.sh HOME/}
home=${home%/}
root=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
child=""
stop() {
  [[ -n "$child" ]] && kill "$child" 2>/dev/null
  exit 0
}
trap stop TERM INT
while :; do
  IDFON_VOICE_HOME="$home" node "$root/integrations/eve-idfon-voice/live-relay.mjs" >> "$home/live-relay.log" 2>&1 &
  child=$!
  wait "$child"
  echo "{\"ts\":\"$(date -u +%FT%TZ)\",\"level\":\"warn\",\"service\":\"eve-idfon-voice\",\"target\":\"idfon.live-relay\",\"message\":\"relay exited; restarting\"}" >> "$home/live-relay.log"
  sleep 1
done
