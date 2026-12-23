#!/bin/bash
# Serve the live-voice agent (Eve app + idfon channel holder, which also
# serves the agent's bridge routes) as a long-lived local service against the
# real daemon, and print what the Apple apps need to pair with it.
#
#   scripts/live-voice-serve.sh                  # foreground
#   scripts/live-voice-serve.sh &                # background
#
# Requires the daemon on --socket (default /tmp/idfon/idfond.sock) and
# AI_GATEWAY_API_KEY (GPT-Live voice sessions + gpt-6-luna delegation), from
# the environment or idfon-sdk/.env (scripts/lib/core.sh).
#
# GPT-Live is one voice backend (full-duplex model). This script serves a
# voice agent; set EVE_IDFON_BIN/EVE_IDFON_PKG to run a different backend
# runner (e.g. eve-idfon-voice for the cascade). See docs/voice-agent.md.
# Optional: EVE_IDFON_MODEL (orchestrator; default openai/gpt-6-luna).
#
# Prints, then stays in the foreground:
#   contact:  <endpoint-addr JSON>          -> `pnpm pair --eve-ticket <json>`
#   ticket:   <capability-ticket JSON>      -> mac `-pair-ticket eve <json>`,
#                                              iOS `-pair-ticket eve <json>`
#
# The holder key persists per instance at
# ${EVE_VOICE_HOME:-$HOME/.idfon/$EVE_INSTANCE} so each contact keeps one
# identity across restarts — pair once. EVE_INSTANCE (default: the agent
# name) keys the identity/home/port, so several contacts can run the same
# agent with different EVE_IDFON_MODEL and separate identities. EVE_CONTACT_NAME
# (default: the instance) is the display name printed in the pairing command;
# the app may still rename the contact locally.

set -euo pipefail

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
. "$root/scripts/lib/core.sh"
. "$root/scripts/lib/pidfile.sh"
idfon_require_relay
# The user's daemon: the CLI may start it (the mac app, else idfond), as before.
export IDFON_NO_AUTOSTART=0
cli="${IDFON_CLI:-$core_target/release/idfon}"
socket="${IDFON_SOCKET:-/tmp/idfon/idfond.sock}"
agent="${EVE_AGENT:-llm}"
# Per-agent serve defaults: `agents/<agent>/serve.env`, KEY=VALUE lines that
# apply only when the variable is not already set (so the caller still wins).
# This is what lets an agent run with no scripts/<agent>-serve.sh of its own.
serve_env="$root/agents/$agent/serve.env"
if [ -r "$serve_env" ]; then
  while IFS='=' read -r serve_key serve_value; do
    case "$serve_key" in ''|\#*) continue ;; esac
    if [ -z "${!serve_key+x}" ]; then export "$serve_key=$serve_value"; fi
  done < "$serve_env"
fi
# EVE_INSTANCE keys the contact's identity/home/ports. `auto` derives a slug
# from the contact/model so contacts get stable, readable instance names
# instead of ad-hoc ones; unset keeps the agent name.
instance="${EVE_INSTANCE:-$agent}"
if [ "$instance" = auto ]; then
  slug_source="${EVE_CONTACT_NAME:-${EVE_IDFON_MODEL:-$agent}}"
  instance=$(printf '%s' "$slug_source" | tr '[:upper:]' '[:lower:]' \
    | sed -E 's/[^a-z0-9]+/-/g; s/^-+//; s/-+$//')
  [ -n "$instance" ] || instance="$agent"
fi
home="${EVE_VOICE_HOME:-$HOME/.idfon/$instance}"
# Reuse a named instance's saved launch profile on restart. It is trusted shell
# config owned by this local account and is authoritative for that instance.
instance_env="$home/instance.env"
if [ -r "$instance_env" ]; then
  . "$instance_env"
  agent="${EVE_AGENT:-$agent}"
  instance="${EVE_INSTANCE:-$instance}"
  home="${EVE_VOICE_HOME:-$HOME/.idfon/$instance}"
fi
contact_name="${EVE_CONTACT_NAME:-$instance}"
# Tickets, logs and pairing.txt in it are nobody else's to read.
mkdir -p "$home" && chmod 700 "$home"
# Live config: the agent's own, or an override for a provider tryout
# (scripts/voice-serve.sh passes EVE_LIVE_CONFIG). Resolved and validated up
# front: an explicitly configured live config that does not exist is an
# operator error, and starting with none makes the holder advertise no `voice`
# block, which callers then misread as a legacy ticket.
live_config_path="${EVE_LIVE_CONFIG:-$root/agents/$agent/live.json}"
live_args=()
if [ -n "${EVE_LIVE_CONFIG:-}" ] && [ ! -f "$live_config_path" ]; then
  echo "EVE_LIVE_CONFIG points at a missing live config: $live_config_path" >&2
  [ -r "$instance_env" ] && echo "  (check the saved profile $instance_env)" >&2
  exit 1
fi
if [ ! -d "$root/agents/$agent" ]; then
  echo "no agent '$agent' under $root/agents" >&2
  [ -r "$instance_env" ] && echo "  (EVE_AGENT may come from the saved profile $instance_env)" >&2
  exit 1
fi
if [ -f "$live_config_path" ]; then
  live_args=(--live-config "$live_config_path")
fi
# Pin the holder's UDP port so its endpoint address survives restarts and the
# apps do not need re-pairing. Deterministic per agent, persisted, overridable.
port_file="$home/endpoint-port"
# True when another instance under ~/.idfon has pinned port $1.
pinned_elsewhere() {
  local file
  for file in "$HOME"/.idfon/*/endpoint-port; do
    [ "$file" = "$port_file" ] && continue
    [ -s "$file" ] && [ "$(cat "$file")" = "$1" ] && return 0
  done
  return 1
}
if [ -n "${EVE_VOICE_PORT:-}" ]; then
  endpoint_port="$EVE_VOICE_PORT"
elif [ -s "$port_file" ]; then
  endpoint_port=$(cat "$port_file")
else
  endpoint_port=$((58000 + $(printf '%s' "$instance" | cksum | awk '{print $1}') % 1000))
  # Names can hash to the same port (monitor and radio-world both give 58330);
  # take the next one no other instance has pinned.
  probes=0
  while pinned_elsewhere "$endpoint_port" && [ "$probes" -lt 1000 ]; do
    endpoint_port=$((58000 + (endpoint_port - 58000 + 1) % 1000))
    probes=$((probes + 1))
  done
fi
if pinned_elsewhere "$endpoint_port"; then
  echo "warning: endpoint port $endpoint_port is also pinned by another instance; whichever starts second" >&2
  echo "         gets a random port. Delete $port_file to pick a free one." >&2
fi
printf '%s' "$endpoint_port" > "$port_file" 2>/dev/null || true
integration="$root/integrations/eve-idfon"

# Holder runner. Default is the voice-agent runner carrying the full-duplex
# GPT-Live backend; `live.json` selects the backend (`gpt-live`, `cascade`,
# `relay`). The cascade demo uses the same binary with a different config.
holder_pkg="${EVE_IDFON_PKG:-idfon-voice-agent}"
holder_bin="${EVE_IDFON_BIN:-eve-idfon-voice}"
# Cargo features for the holder package. `gpt-live` links the OpenAI Live-API
# backend; set empty for a cascade/relay-only build (empty must stay empty, so
# the default uses `-`, not `:-`).
holder_features="${EVE_IDFON_FEATURES-gpt-live}"

# An empty EVE_IDFON_MODEL (e.g. from serve.env) keeps the agent's own default
# (a mock model, for the test agents). Only an AI Gateway model id
# (`provider/model`) needs the gateway key.
model="${EVE_IDFON_MODEL-openai/gpt-6-luna}"
if [ -n "$model" ]; then
  export EVE_IDFON_MODEL="$model"
else
  unset EVE_IDFON_MODEL
fi
case "$model" in
  */*) : "${AI_GATEWAY_API_KEY:?AI_GATEWAY_API_KEY must be set for model $model}" ;;
esac

# Fold the agent's own `idfon.json` manifest into the live config, so the
# holder serves it as a resource (`idfon://<holder>/idfon.json`) and merges its
# voice catalog over the config-derived defaults (the agent integrates or
# overrides per option id). No file = the holder serves config-derived info.
if [ -f "$live_config_path" ] && [ -f "$root/agents/$agent/idfon.json" ]; then
  jq -c --slurpfile manifest "$root/agents/$agent/idfon.json" \
    '. + { idfon_manifest: $manifest[0] }' "$live_config_path" > "$home/live.json"
  live_args=(--live-config "$home/live.json")
fi

mkdir -p "$home"
key="$home/holder.key"
if [ ! -s "$key" ]; then
  # 32 random bytes as hex (the holder's key format). Never $RANDOM: that is
  # ~30 bits, so the identity key would be guessable.
  (umask 077 && openssl rand -hex 32 > "$key")
fi
case "$(cat "$key")" in
  0000000000000000000000000000000000000000*)
    echo "warning: $key was generated with a weak RNG (older serve script)." >&2
    echo "         Delete it to mint a strong key; callers must re-pair afterwards." >&2 ;;
esac

# Build locks: a directory holding its owner's pid; a dead owner's lock is
# taken over. Staleness is checked inside it, so later agents skip the build
# an earlier one just did.
take_lock() {
  mkdir -p "$(dirname "$1")"
  until mkdir "$1" 2>/dev/null; do
    lock_pid=$(cat "$1/pid" 2>/dev/null || true)
    if [ -n "$lock_pid" ] && ! kill -0 "$lock_pid" 2>/dev/null; then
      rm -rf "$1"
      continue
    fi
    sleep 0.5
  done
  echo $$ > "$1/pid"
}
# One Rust build at a time: `pnpm agent restart all` starts every agent at
# once, and two `codesign`s of the shared dylib race ("No such file or
# directory").
build_lock="$core_target/.serve-build.lock"
take_lock "$build_lock"
# Build when the holder is missing or any Rust source it is built from is
# newer. Existence alone is not enough: a stale binary silently outlives a
# source change (e.g. the voice-route gate), so check mtimes too.
holder_bin_path="$core_target/release/$holder_bin"
stale=0
if [ ! -x "$holder_bin_path" ]; then
  stale=1
elif [ -n "$(
  find "$root/crates" "$core/crates" \
    "$root/Cargo.toml" "$root/Cargo.lock" \
    "$core/Cargo.toml" "$core/Cargo.lock" \
    -newer "$holder_bin_path" -print -quit 2>/dev/null
)" ]; then
  stale=1
fi
if [ "$stale" = 1 ] || [ "${FORCE_BUILD:-}" = 1 ]; then
  core_cargo build --release -p iroh-c-ffi
  core_cargo build --release -p idfond && cargo build --release -p idfon-cli
  cargo build --release -p "$holder_pkg" ${holder_features:+--features "$holder_features"}
  codesign --force -s - "$core_target/release/libiroh_c_ffi.dylib" \
    "$core_target/release/$holder_bin" "$core_target/release/idfond"
fi
rm -rf "$build_lock"

# The agent runs where it lives (`agents/<name>`); it is never copied into the
# instance home. The home holds only the holder's identity, key, tickets,
# journal and logs. The bridge URL (the holder's HTTP side) is injected at
# runtime (the agent's idfon extension reads `IDFON_BRIDGE_URL`), so one build
# per agent backs every contact.
agent_dir="$root/agents/$agent"
# Instances of one agent (llm, voice and the agency roster runs) share its
# build in agents/<agent>/.output, so it is built by one start at a time.
eve_build_lock="$agent_dir/.eve/serve-build.lock"
take_lock "$eve_build_lock"
bridge_port=$(python3 - <<'PY'
import socket
with socket.socket() as s:
    s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])
PY
)
eve_port=$(python3 - <<'PY'
import socket
with socket.socket() as s:
    s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])
PY
)
# Model selection is compiled into Eve's agent manifest, so instances sharing
# one agent source must rebuild when their configured model differs.
compiled_model=$(python3 "$root/scripts/lib/eve-model.py" "$agent_dir")
# An empty model keeps the agent's own default, whatever the build has, and a
# dynamic model (read from EVE_IDFON_MODEL at runtime) serves any model.
model_differs=0
if [ -n "$model" ] && [ "$compiled_model" != dynamic ] && [ "$compiled_model" != "$model" ]; then
  model_differs=1
fi
# Other instances serving from this build (their Nitro servers run it).
build_in_use() { pgrep -f "$agent_dir/.output/server/index.mjs" >/dev/null 2>&1; }
# An agent that sends a page bundles it first (agents/feedback/page/build.mjs).
if [ -f "$agent_dir/page/build.mjs" ]; then
  (cd "$agent_dir" && node page/build.mjs >"$home/page-build.log" 2>&1) || {
    echo "page build failed; see $home/page-build.log" >&2
    exit 1
  }
fi
# Build in place when missing or stale (`pnpm agent build` does the same).
if [ ! -d "$agent_dir/.output" ] || [ "$model_differs" = 1 ] || \
   [ "${FORCE_BUILD:-}" = 1 ] || \
   [ "$agent_dir/package.json" -nt "$agent_dir/.output" ] || \
   [ -n "$(find "$agent_dir/agent" -newer "$agent_dir/.output" -print -quit 2>/dev/null)" ] || \
   [ -n "$(find "$integration/dist" -newer "$agent_dir/.output" -print -quit 2>/dev/null)" ]; then
  if [ "$model_differs" = 1 ] && [ -d "$agent_dir/.output" ] && build_in_use; then
    rm -rf "$eve_build_lock"
    echo "agents/$agent is built for ${compiled_model:-another model} and other instances serve from that build;" >&2
    echo "  $instance needs $model. Instances of one agent share one build (one model) until" >&2
    echo "  agent hosting step 5; stop the other $agent instances first." >&2
    exit 1
  fi
  build_in_use && echo "note: rebuilding agents/$agent while other instances serve from it; restart them too" >&2
  (cd "$agent_dir" && npx --offline eve build >"$home/eve-build.log" 2>&1)
fi
rm -rf "$eve_build_lock"
export IDFON_BRIDGE_URL="http://127.0.0.1:$bridge_port"
# Per-instance bridge secret: random, persisted, never the old shared test
# value (any local process knowing it could drive the agent's bridge).
bridge_secret_file="$home/bridge-secret"
if [ ! -s "$bridge_secret_file" ]; then
  (umask 077 && openssl rand -hex 16 > "$bridge_secret_file")
fi
IDFON_BRIDGE_SECRET=$(cat "$bridge_secret_file")
export IDFON_BRIDGE_SECRET

# Daemon identity = the holder's ticket subject and the peer the apps add.
# The identity key (`public_key`), never the endpoint id: the holder matches
# a ticket's subject and its allow list against the key a message is signed
# with (`sender.peer_id`), and since identities split from endpoints (#56)
# the two differ, so an endpoint-id subject is refused.
daemon_id=$("$cli" --socket "$socket" status --json | jq -r '.result.identity.public_key // empty')
[ -n "$daemon_id" ] || { echo "cannot read daemon identity on $socket" >&2; exit 1; }

# Every sender the agent should accept: the daemon itself, every daemon peer,
# and every endpoint we have already minted a subject-bound ticket for. The
# ticket files keep devices reachable across a daemon state reset, which
# empties peer list while the devices still hold their tickets. Each sender
# also needs its own ticket, minted further down.
extra_senders() {
  "$cli" --socket "$socket" peer list --json \
    | jq -r '.result.peers[]? | .id | select(. != null)' 2>/dev/null
  for f in "$home"/capability-ticket-*.json; do
    [ -e "$f" ] || continue
    basename "$f" .json | sed 's/^capability-ticket-//'
  done
}
allow_args=(--allow "$daemon_id")
while IFS= read -r endpoint; do
  [ -n "$endpoint" ] && [ "$endpoint" != "$daemon_id" ] && allow_args+=(--allow "$endpoint")
done < <(extra_senders | awk '!seen[$0]++')

# Stop anything left from a previous run of THIS home (a serve killed without
# its trap), and drop pid files that name anything else: a stale file must
# neither block the start nor kill a stranger (scripts/lib/pidfile.sh).
# Each pid is checked against the command it was started with.
eve_cwd="$home/eve"
holder_pattern="* serve --home $home *"
eve_pattern="*/.output/server/index.mjs*"
relay_pattern="*live-relay-supervisor.sh $home/"
tyger_pattern="*tyger-relay.mjs*"
pidfile_clear "$home/holder.pid" "$holder_pattern"
pidfile_clear "$home/bridge.pid" "*bridge.mjs*"  # from before the holder served the bridge
pidfile_clear "$home/eve.pid" "$eve_pattern" "$eve_cwd"
pidfile_clear "$home/live-relay.pid" "$relay_pattern"
# tyger-relay.pid (the opt-in harness) is left as before: its command line
# names no home, so a leftover cannot be told from another home's relay.
# Every exit, a failed start included, stops what this run started (and
# only that: a pid file a newer run rewrote is left alone).
holder_child=""
eve_child=""
relay_pid=""
relay_pidfile=""
relay_pattern_used=""
stop_children() {
  pidfile_release "$home/holder.pid" "$holder_child" "$holder_pattern"
  pidfile_release "$home/eve.pid" "$eve_child" "$eve_pattern" "$eve_cwd"
  [ -n "$relay_pattern_used" ] && pidfile_release "$home/$relay_pidfile" "$relay_pid" "$relay_pattern_used"
  # The agency provisioner (agency-serve.sh) belongs to the home, whichever
  # run started it.
  local provisioner
  if provisioner=$(pidfile_pid "$home/agency-provisioner.pid" "*agency-provisioner.mjs*"); then
    kill "$provisioner" 2>/dev/null || true
  fi
  rm -f "$home/agency-provisioner.pid"
  return 0
}
trap stop_children EXIT
sleep 0.5
# Senders admitted after startup (e.g. an agency invite) are appended here by
# the provisioner; the holder reloads the file while running.
touch "$home/allowed-peers"
# Reply credential: to answer the agency's A2A intro the holder must present a
# ticket the agency issued for US (subject = our holder endpoint id). Fetch it
# before the holder starts so it can be loaded with --reply-ticket-file; the
# agency also admits us as a sender when it mints. Our endpoint id is derived
# from the key, so this does not need the holder running.
reply_args=()
# The agency provisioner's secret: env, else the per-machine file
# scripts/agency-serve.sh writes. Never a built-in default.
agency_secret="${AGENCY_PROVISIONER_SECRET:-$(cat "${AGENCY_SECRET_FILE:-$HOME/.idfon/agency/provisioner-secret}" 2>/dev/null || true)}"
if [ -n "${AGENCY_URL:-}" ] && [ -z "$agency_secret" ]; then
  echo "AGENCY_URL is set but no provisioner secret was found; not registering with the agency" >&2
  AGENCY_URL=""
fi
# Secret headers reach curl through a file (`-H @file`), never its command
# line, where `ps` shows them.
agency_header() { printf 'x-idfon-provisioner-secret: %s\n' "$agency_secret"; }
agency_up() {
  curl -fsS -o /dev/null -H @<(agency_header) "$AGENCY_URL/catalog" 2>/dev/null
}
# `pnpm agent start all` starts the agency and its roster runs together: wait
# for the provisioner while the agency is starting, not when it is down.
if [ -n "${AGENCY_URL:-}" ] && ! agency_up; then
  agency_serve=$(cat "$HOME/.idfon/agency/serve.pid" 2>/dev/null || true)
  waited=0
  while [ "$waited" -lt 60 ] && [ -n "$agency_serve" ] && kill -0 "$agency_serve" 2>/dev/null && ! agency_up; do
    sleep 1
    waited=$((waited + 1))
  done
  agency_up || echo "the agency provisioner is not up at $AGENCY_URL; restart $instance once the agency runs" >&2
fi
if [ -n "${AGENCY_URL:-}" ]; then
  self_id=$("$core_target/release/$holder_bin" --key-file "$key" id 2>/dev/null)
  if [ -n "$self_id" ] && [ "$self_id" != null ]; then
    # The ticket is the holder's token (an older file may hold another key's
    # ticket, so it is never reused).
    if reply_ticket=$(curl -fsS -X POST "$AGENCY_URL/reply-ticket" \
        -H 'content-type: application/json' \
        -H @<(agency_header) \
        -d "{\"peer_id\":\"$self_id\"}" | jq -er .ticket); then
      (umask 077 && printf '%s\n' "$reply_ticket" > "$home/reply-ticket.json.new") \
        && mv "$home/reply-ticket.json.new" "$home/reply-ticket.json"
      reply_args=(--reply-ticket-file "$home/reply-ticket.json")
    else
      echo "reply ticket fetch failed; A2A replies to the agency will be denied" >&2
    fi
  fi
fi
# One process: the holder posts turns to the agent's Eve server and serves
# the bridge routes on $bridge_port (secret from IDFON_BRIDGE_SECRET, above).
# It runs until killed; while Eve is down, turns wait in its journal
# ($home/turns-open/). Its log, the bridge lines included, is holder.log.
(umask 077 && : >"$home/holder.log") && chmod 600 "$home/holder.log"
rm -f "$home/holder.sock" "$home/bridge.log" "$home/bridge.out"
IDFON_ENDPOINT_PORT="$endpoint_port" IDFON_LOG_FILE="$home/holder.log" RUST_LOG="${RUST_LOG:-info}" \
  "$core_target/release/$holder_bin" --key-file "$key" serve \
  --home "$home" --eve-url "http://127.0.0.1:$eve_port" --port "$bridge_port" \
  "${allow_args[@]}" --allow-file "$home/allowed-peers" \
  ${live_args[@]+"${live_args[@]}"} \
  ${reply_args[@]+"${reply_args[@]}"} \
  >"$home/holder.ticket" 2>>"$home/holder.log" &
holder_child=$!
echo "$holder_child" > "$home/holder.pid"
for _ in $(seq 1 150); do [ -s "$home/holder.ticket" ] && break; sleep 0.1; done
if [ ! -s "$home/holder.ticket" ]; then
  echo "holder failed to start; last lines of $home/holder.log:" >&2
  tail -5 "$home/holder.log" >&2
  exit 1
fi
for _ in $(seq 1 150); do
  curl -fsS "http://127.0.0.1:$bridge_port/health" >/dev/null 2>&1 && break
  sleep 0.1
done

# Agent tools reach their own bridge (for A2A card requests) via the URL
# exported above; persist it so a companion process can find it.
printf '%s' "$IDFON_BRIDGE_URL" > "$home/bridge-url" 2>/dev/null || true

# Companion: OUR voice engine (live-relay: the tyger endpointer + STT + TTS)
# for backend=relay configs, wrapping THIS instance's eve agent as the brain.
# It binds the bridge URL at ITS start, so it must restart with the holder
# (the stale-relay outage class). ENGINE=harness runs the tyger-s2s reference stack
# instead (A/B oracle; needs its own run.sh + TYGER_URL).
if [ "$(jq -r '.backend // empty' "$live_config_path" 2>/dev/null)" = "relay" ]; then
  if [ "${ENGINE:-voice}" = "harness" ]; then
    TYGER_URL="${TYGER_URL:-ws://127.0.0.1:7860/ws}" \
    IDFON_BRIDGE_URL="$IDFON_BRIDGE_URL" IDFON_BRIDGE_SECRET="$IDFON_BRIDGE_SECRET" \
    ${TYGER_API_SECRET:+TYGER_API_SECRET="$TYGER_API_SECRET"} \
      nohup node "$root/integrations/eve-idfon-voice/tyger-relay.mjs" \
        > "$home/tyger-relay.log" 2>&1 &
    relay_pid=$!
    relay_pidfile=tyger-relay.pid
    relay_pattern_used=$tyger_pattern
    echo "$relay_pid" > "$home/tyger-relay.pid"
    echo "companion: tyger relay ($relay_pid -> $TYGER_URL)"
  else
    self_id=$(head -1 "$home/holder.ticket" | jq -r .id)
    wrap_ticket=$(cat "$home/capability-ticket-$self_id.json" 2>/dev/null \
      || cat "$home/capability-ticket.json" 2>/dev/null || echo null)
    engine=$(jq -nc --arg pid "$self_id" --arg ticket "$wrap_ticket" '{
      stt: {provider: "deepgram", api_key_env: "DEEPGRAM_API_KEY"},
      tts: {provider: "deepgram", voice: "aura-2-thalia-en", api_key_env: "DEEPGRAM_API_KEY"},
      wrap: {peer_id: $pid, endpoint_id: $pid, ticket: $ticket, local: true}}')
    # Supervised (restarted when it exits): scripts/lib/live-relay-supervisor.sh.
    # The serve script's exit stops the supervisor, and the relay with it.
    IDFON_BRIDGE_URL="$IDFON_BRIDGE_URL" IDFON_BRIDGE_SECRET="$IDFON_BRIDGE_SECRET" \
    IDFON_VOICE_ENGINE="$engine" \
      bash "$root/scripts/lib/live-relay-supervisor.sh" "$home/" &
    relay_pid=$!
    relay_pidfile=live-relay.pid
    relay_pattern_used=$relay_pattern
    echo "$relay_pid" > "$home/live-relay.pid"
    echo "companion: live-relay ($relay_pid supervised, tyger endpointer, brain=self agent)"
  fi
fi

# Optional self-registration: when AGENCY_URL is set, this agent issues a
# card bound to the agency (subject = agency peer id) with its OWN holder
# and registers it. The agency signs nothing and never reads our key.
if [ -n "${AGENCY_URL:-}" ]; then
  dir_peer="${AGENCY_PEER:-}"
  if [ -z "$dir_peer" ] && [ -s "$HOME/.idfon/agency/holder.ticket" ]; then
    dir_peer=$(head -1 "$HOME/.idfon/agency/holder.ticket" | jq -r .id)
  fi
  if [ -n "$dir_peer" ]; then
    grep -qxF "$dir_peer" "$home/allowed-peers" 2>/dev/null || printf '%s\n' "$dir_peer" >> "$home/allowed-peers"
    card=$(curl -fsS -X POST "http://127.0.0.1:$bridge_port/card" \
      -H 'content-type: application/json' \
      -H @<(printf 'x-idfon-channel-secret: %s\n' "$IDFON_BRIDGE_SECRET") \
      -d "{\"subject\":\"$dir_peer\",\"capabilities\":[\"agent.receive\"]}") || card=''
    if [ -n "$card" ]; then
      body=$(jq -nc --arg name "$contact_name" --arg model "$model" \
        --argjson addr "$(printf '%s' "$card" | jq -c '.endpoint_addr')" \
        --argjson ticket "$(printf '%s' "$card" | jq -c '.ticket')" \
        '{name:$name, model:$model, endpoint_addr:$addr, capability_ticket:$ticket}')
      curl -fsS -o /dev/null -X POST "$AGENCY_URL/register" -H 'content-type: application/json' \
        -H @<(agency_header) -d "$body" \
        && echo "registered $model with agency ($AGENCY_URL)" \
        || echo "agency registration failed" >&2
    else
      echo "agency registration failed: no card from holder" >&2
    fi
  fi
fi
# The agent's Nitro server directly, not `eve start`: that wrapper only spawns
# this server and relays its output (one more process, 40-85 MB per agent).
# Same environment it sets; the agent folders have no .env files for it to load.
# It runs in the instance's own folder: a built server keeps its local world
# (sessions, runs) in <cwd>/.eve/.workflow-data, Eve allows one process per
# world folder, and since 1.1 a starting server recovers every active run it
# finds there, so instances sharing agents/<agent> would run each other's
# sessions. The build stays shared; the server also reads its just-bash
# template from <cwd>/.eve/sandbox-cache, so that is linked to the build's.
# 0700, like the holder's chat/ and turns-open/: an active session's world
# holds its messages.
mkdir -p "$eve_cwd/.eve/sandbox-cache/just-bash"
chmod 700 "$eve_cwd"
ln -sfn "$agent_dir/.eve/sandbox-cache/just-bash/templates" "$eve_cwd/.eve/sandbox-cache/just-bash/templates"
ms_now() { perl -MTime::HiRes=time -e 'printf "%d\n", time * 1000'; }
eve_t0=$(ms_now)
(cd "$eve_cwd" && exec env -u TEST -u CI -u SERVER_SHUTDOWN_TIMEOUT -u NITRO_UNIX_SOCKET \
  HOST=127.0.0.1 NITRO_HOST=127.0.0.1 PORT="$eve_port" NITRO_PORT="$eve_port" \
  node "$agent_dir/.output/server/index.mjs") \
  >"$home/eve.log" 2>&1 &
eve_child=$!
echo "$eve_child" > "$home/eve.pid"
eve_up=0
for _ in $(seq 1 200); do
  curl -sS -o /dev/null "http://127.0.0.1:$eve_port/idfon/turn" 2>/dev/null && { eve_up=1; break; }
  sleep 0.1
done
# Spawn to listening: one input to the agent's idle timeout once agents start
# on demand (crates/eve-idfon/src/stats.rs).
if [ "$eve_up" = 1 ]; then
  eve_t1=$(ms_now)
  printf '{"ts_ms":%s,"event":"cold_start","ms":%s}\n' "$eve_t1" "$((eve_t1 - eve_t0))" >> "$home/stats.jsonl"
fi

# Capability tickets: holder-signed, subject-bound to each sender (the holder
# rejects a ticket whose subject != the message's sender id), covering the
# message ingress the apps' sends need. One file per peer.
"$core_target/release/$holder_bin" --key-file "$key" ${live_args[@]+"${live_args[@]}"} ticket \
  --subject "$daemon_id" > "$home/capability-ticket.json"
while IFS= read -r endpoint; do
  "$core_target/release/$holder_bin" --key-file "$key" ${live_args[@]+"${live_args[@]}"} ticket \
    --subject "$endpoint" > "$home/capability-ticket-$endpoint.json"
done < <(extra_senders | awk '!seen[$0]++')

contact=$(head -n 1 "$home/holder.ticket")
holder_pid=$(printf '%s' "$contact" | jq -r .id)

# Grants on the DAEMON side: the apps' sends carry the holder's capability
# ticket; the holder's replies need message.receive/send grants keyed by the
# holder's endpoint id (not the peer display name — grant subjects are
# matched against peer.id, and channel peers must have id == endpoint id).
"$cli" --socket "$socket" access allow --subject "$holder_pid" --capability message.send >/dev/null
"$cli" --socket "$socket" access allow --subject "$holder_pid" --capability message.receive >/dev/null
{
  echo "$agent agent is up (holder $holder_pid, endpoint udp :$endpoint_port, bridge :$bridge_port, eve :$eve_port)"
  echo
  echo "contact:  $contact"
  echo
  echo "ticket:   $(cat "$home/capability-ticket.json")   # subject: this daemon"
  for f in "$home"/capability-ticket-*.json; do
    [ -e "$f" ] || continue
    echo "ticket:   $(cat "$f")"
    echo "          ^ subject: peer $(basename "$f" .json | sed "s/capability-ticket-//")"
  done
  echo
  echo "pairing:"
  echo "  # the peer id MUST be the holder's endpoint id (channel peers need id == endpoint id)"
  echo "  # each app installs the ticket subject-bound to ITS OWN endpoint id"
  echo "  idfon --socket $socket peer add $holder_pid --name \"$contact_name\" --endpoint-id $holder_pid --endpoint-addr \"\$(head -1 $home/holder.ticket)\""}
  echo "  pnpm pair --eve-ticket \"\$(head -1 $home/holder.ticket)\""
  echo "  open Idfon.app with: -pair-ticket $holder_pid \"\$(cat $home/capability-ticket.json)\""
  echo "  (iOS: devicectl launch ... -- -pair-ticket $holder_pid \"\$(cat $home/capability-ticket-<ios-identity-key>.json)\")"
} | tee "$home/pairing.txt"

echo
echo "serving; Ctrl-C to stop"
wait
