#!/bin/bash
# Serve the bench peer (relay/message latency + voice-turn reports) with the
# shared serve script. Same output/pairing contract as live-voice-serve.sh:
# prints the contact/ticket pairing lines, then stays in the foreground.
# Sourced (not exec'd) so the process keeps this script's name for `pnpm agent`.
export EVE_AGENT="${EVE_AGENT:-bench}"
# Empty: the bench's own mock model, not the serve script's paid default, so a
# contact cannot talk a model into running the benchmarks.
export EVE_IDFON_MODEL="${EVE_IDFON_MODEL-}"
. "$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)/live-voice-serve.sh" "$@"
