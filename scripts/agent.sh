#!/usr/bin/env bash
set -euo pipefail

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
. "$root/scripts/lib/pidfile.sh"
action=${1:-}
name=${2:-}
roster="$root/agents/agency/roster.json"

# An *agent* is an identity + config + process (one home, one identity, one
# pinned port). Callers are *sessions*: runtime-only, created on their first
# turn and gone when the agent stops.
# `all` covers the agents with an Eve agent (`agents/<name>/agent/agent.ts`),
# then the agency's roster runs that are set up (below).
# radio has only a serve script, which needs an instance argument, so it is
# started directly (`scripts/radio-serve.sh <instance>`), never by `all`.
#
# Roster runs (agents/agency/roster.json) are named runs of an agent (`agent`,
# default llm), each with its own home, identity and model, which the agency
# introduces to callers. `pnpm agent start <instance>` starts one; a run
# without a home is set up by that first start (it mints a key). `all` covers
# the runs whose home has a key, after the agents, so the agency is starting
# when they register with it.
available_agents() {
  local directory candidate
  for directory in "$root"/agents/*; do
    [[ -d "$directory" ]] || continue
    candidate=${directory##*/}
    [[ -f "$directory/agent/agent.ts" ]] || continue
    serve_script "$candidate" >/dev/null && printf '%s ' "$candidate"
  done
  return 0
}

# The serve script for an agent: its own scripts/<agent>-serve.sh when it has
# special needs, else the shared live-voice-serve.sh (defaults from
# agents/<agent>/serve.env). Any agents/<name>/agent/agent.ts is servable.
serve_script() {
  if [[ -f "$root/scripts/$1-serve.sh" ]]; then
    printf '%s' "$root/scripts/$1-serve.sh"
  elif [[ -f "$root/agents/$1/agent/agent.ts" ]]; then
    printf '%s' "$root/scripts/live-voice-serve.sh"
  else
    return 1
  fi
}

all_agents() {
  local directory candidate
  for directory in "$root"/agents/*; do
    [[ -d "$directory" ]] || continue
    candidate=${directory##*/}
    printf '%s ' "$candidate"
  done
  return 0
}

agent_home() { printf '%s' "${EVE_VOICE_HOME:-$HOME/.idfon/$1}"; }

roster_instances() {
  [[ -r "$roster" ]] || return 0
  jq -r '.contacts[]?.instance // empty' "$roster" | tr '\n' ' '
}

roster_field() {
  jq -r --arg i "$1" --arg f "$2" 'first(.contacts[]? | select(.instance == $i) | .[$f] // empty) // empty' "$roster"
}

# A roster run, unless an agent has the same name (the agent wins).
is_roster_instance() {
  [[ ! -d "$root/agents/$1" && " $(roster_instances) " == *" $1 "* ]]
}

roster_home() {
  local home
  home=$(roster_field "$1" home)
  [[ "$home" == "~/"* ]] && home="$HOME/${home:2}"
  printf '%s' "${home:-$HOME/.idfon/$1}"
}

# Roster runs that are set up (their home has a key).
ready_roster() {
  local instance
  for instance in $(roster_instances); do
    is_roster_instance "$instance" || continue
    [[ -s "$(roster_home "$instance")/holder.key" ]] && printf '%s ' "$instance"
  done
  return 0
}

# Voice mode the agent advertises: `voice_route.mode` from its live config,
# else client-cascade (no live config).
agent_mode() {
  local live="$root/agents/$1/live.json" mode=""
  if [[ -f "$live" ]]; then
    mode=$(jq -r '.voice_route.mode // empty' "$live" 2>/dev/null || true)
    [[ -n "$mode" ]] || mode=$(jq -r '.backend // empty' "$live" 2>/dev/null || true)
  fi
  printf '%s' "${mode:-client-cascade}"
}

# The serve script serving a home, whoever started it: the nearest
# `*-serve.sh` ancestor of a process whose command line names the home.
serve_owner() {
  local pid command _
  for pid in $(pgrep -f "$1/" 2>/dev/null || true); do
    for _ in 1 2 3 4 5; do
      command=$(ps -p "$pid" -o command= 2>/dev/null || true)
      [[ -n "$command" ]] || break
      if [[ "$command" == *-serve.sh* ]]; then
        printf '%s' "$pid"
        return 0
      fi
      pid=$(ps -p "$pid" -o ppid= 2>/dev/null | tr -d ' ')
      [[ "$pid" =~ ^[0-9]+$ && "$pid" -gt 1 ]] || break
    done
  done
  return 1
}

# The pid in a home's serve.pid while it is a live serve script.
managed_pid() {
  local pid command
  [[ -r "$1/serve.pid" ]] || return 1
  read -r pid < "$1/serve.pid" || return 1
  [[ "$pid" =~ ^[0-9]+$ ]] && kill -0 "$pid" 2>/dev/null || return 1
  command=$(ps -p "$pid" -o command= 2>/dev/null || true)
  [[ "$command" == *-serve.sh* ]] || return 1
  printf '%s' "$pid"
}

# Prints "<pid> <status>" for a home: running (started by pnpm agent),
# running* (serving, started some other way) or stopped.
home_status() {
  local pid
  if pid=$(managed_pid "$1"); then
    printf '%s running\n' "$pid"
  elif pid=$(serve_owner "$1"); then
    printf '%s running*\n' "$pid"
  else
    printf '%s stopped\n' -
  fi
}

list_agents() {
  local agent home port pid status instance model
  printf '%-14s %-7s %-10s %-6s %-16s %s\n' AGENT PID STATUS PORT MODE HOME
  for agent in $(all_agents); do
    home=$(agent_home "$agent")
    port="-"; [[ -s "$home/endpoint-port" ]] && port=$(cat "$home/endpoint-port")
    read -r pid status < <(home_status "$home")
    printf '%-14s %-7s %-10s %-6s %-16s %s\n' \
      "$agent" "$pid" "$status" "$port" "$(agent_mode "$agent")" "$home"
  done
  if [[ -n "$(roster_instances)" ]]; then
    printf '\n%-14s %-7s %-10s %-6s %-26s %s\n' ROSTER PID STATUS PORT MODEL HOME
    for instance in $(roster_instances); do
      is_roster_instance "$instance" || continue
      home=$(roster_home "$instance")
      model=$(roster_field "$instance" model)
      port="-"; [[ -s "$home/endpoint-port" ]] && port=$(cat "$home/endpoint-port")
      read -r pid status < <(home_status "$home")
      [[ "$status" == stopped && ! -s "$home/holder.key" ]] && status="not set up"
      printf '%-14s %-7s %-10s %-6s %-26s %s\n' \
        "$instance" "$pid" "$status" "$port" "${model:--}" "$home"
    done
  fi
  printf '\n  running*   = serving, but not started by pnpm agent (restart takes it over)\n'
  printf '  not set up = no home yet; `pnpm agent start <run>` sets it up, `all` skips it\n'
  return 0
}

usage() {
  printf 'Usage: pnpm agent {start|stop|restart|kill|build|clean} <agent|all>\n' >&2
  printf '       pnpm agent {start|stop|restart|kill} <roster run>\n' >&2
  printf '       pnpm agent {list|served}\n' >&2
  printf 'Served agents: %s\n' "$(available_agents)" >&2
  printf 'All agents:    %s\n' "$(all_agents)" >&2
  printf 'Roster runs:   %s\n' "$(roster_instances)" >&2
  exit 2
}

if [[ "$action" == list ]]; then
  list_agents
  exit 0
fi

# The agents `all` starts, one name per line (for scripts; roster runs are
# not paired directly, so they are not listed).
if [[ "$action" == served ]]; then
  for agent in $(available_agents); do printf '%s\n' "$agent"; done
  exit 0
fi

[[ "$action" == start || "$action" == stop || "$action" == restart || "$action" == kill || "$action" == build || "$action" == clean ]] || usage
[[ "$name" =~ ^[a-zA-Z0-9][a-zA-Z0-9-]*$ ]] || usage

if [[ "$name" == all ]]; then
  status=0
  if [[ "$action" == build || "$action" == clean ]]; then
    targets=$(all_agents)
  else
    targets="$(available_agents)$(ready_roster)"
  fi
  for target in $targets; do
    bash "$0" "$action" "$target" || status=1
  done
  exit "$status"
fi

instance=""
if is_roster_instance "$name"; then
  instance=$name
  agent=$(roster_field "$name" agent)
  agent=${agent:-llm}
  if [[ "$action" == build || "$action" == clean ]]; then
    echo "$name is a roster run of $agent; its build is $agent's: pnpm agent $action $agent" >&2
    exit 2
  fi
  serve=$(serve_script "$agent" || true)
  [[ -n "$serve" ]] || { echo "roster run $name names agent '$agent', which has no agents/$agent/agent/agent.ts" >&2; exit 1; }
  home=$(roster_home "$name")
else
  agent=$name
  serve=$(serve_script "$name" || true)
  if [[ "$action" == build || "$action" == clean ]]; then
    [[ -d "$root/agents/$name" ]] || { echo "no agent '$name' under agents/" >&2; usage; }
  else
    [[ -d "$root/agents/$name" && -n "$serve" ]] || { echo "no agent or roster run '$name' (agents need agents/$name/agent/agent.ts)" >&2; usage; }
  fi
  home=$(agent_home "$name")
fi

agent_dir="$root/agents/$agent"
pidfile="$home/serve.pid"
logfile="$home/serve-manager.log"

if [[ "$action" == build ]]; then
  eve="$agent_dir/node_modules/.bin/eve"
  if [[ ! -x "$eve" ]]; then
    echo "skipped $name: no installed eve (run pnpm install at the repo root)" >&2
    exit 0
  fi
  (cd "$agent_dir" && "$eve" build)
  exit 0
fi

if [[ "$action" == clean ]]; then
  rm -rf "$agent_dir/.output" "$agent_dir/dist"
  echo "cleaned $name"
  exit 0
fi

# Every process below a serve script, deepest last.
descendants() {
  local child
  for child in $(pgrep -P "$1" 2>/dev/null || true); do
    printf '%s\n' "$child"
    descendants "$child"
  done
}

# Stops a serve script with TERM. Its EXIT trap signals what it started and
# exits without waiting, so the children get time to shut down; whatever still
# runs after that was missed (an older script's layout, or a serve that died
# without its trap) and gets TERM, then KILL. Only pids still running the
# command they had before the stop are touched.
stop_serve() {
  local serve_pid=$1 pid command i
  local -a pids=() commands=() live=() left=()
  while IFS= read -r pid; do
    [[ -n "$pid" ]] || continue
    pids+=("$pid")
    commands+=("$(ps -p "$pid" -o command= 2>/dev/null || true)")
  done < <(descendants "$serve_pid")
  kill -TERM "$serve_pid" 2>/dev/null || true
  for _ in $(seq 1 100); do
    kill -0 "$serve_pid" 2>/dev/null || break
    sleep 0.1
  done
  kill -0 "$serve_pid" 2>/dev/null && return 1
  # The snapshot's pids still running what they ran (a pid reused since is
  # someone else's).
  still_running() {
    live=()
    for i in ${pids[@]+"${!pids[@]}"}; do
      command=$(ps -p "${pids[$i]}" -o command= 2>/dev/null || true)
      [[ -n "$command" && "$command" == "${commands[$i]}" ]] && live+=("${pids[$i]}")
    done
    return 0
  }
  for _ in $(seq 1 100); do
    still_running
    [[ ${#live[@]} -eq 0 ]] && return 0
    sleep 0.1
  done
  left=("${live[@]}")
  kill -TERM "${left[@]}" 2>/dev/null || true
  for _ in $(seq 1 50); do
    still_running
    [[ ${#live[@]} -eq 0 ]] && break
    sleep 0.1
  done
  [[ ${#live[@]} -eq 0 ]] || kill -KILL "${live[@]}" 2>/dev/null || true
  echo "  also stopped ${#left[@]} process(es) the serve script left behind"
  return 0
}

if [[ "$action" == restart ]]; then
  bash "$0" stop "$name" || true
  action=start
fi

if [[ "$action" == kill ]]; then
  # Force-stop the serve script and everything under it: the holder, the
  # Nitro server (whose command line does not name the home) and the relays.
  pids=()
  serve_pid=$(managed_pid "$home" || serve_owner "$home" || true)
  if [[ -n "$serve_pid" ]]; then
    pids+=("$serve_pid")
    while IFS= read -r child; do
      [[ -n "$child" ]] && pids+=("$child")
    done < <(descendants "$serve_pid")
  fi
  # The agency provisioner is detached (no $home in its command line), so
  # pgrep below cannot see it — reap it by pidfile, but only while that pid
  # still runs the provisioner (a stale file may name anyone by now).
  if pid=$(pidfile_pid "$home/agency-provisioner.pid" "*agency-provisioner.mjs*"); then
    pids+=("$pid")
  fi
  rm -f "$home/agency-provisioner.pid"
  while IFS= read -r child; do
    pids+=("$child")
  done < <(pgrep -f "$home/" 2>/dev/null || true)
  if [[ ${#pids[@]} -eq 0 ]]; then
    rm -f "$pidfile"
    echo "$name is not running"
    exit 0
  fi
  kill -9 ${pids[@]+"${pids[@]}"} 2>/dev/null || true
  for _ in $(seq 1 20); do
    alive=0
    for pid in ${pids[@]+"${pids[@]}"}; do kill -0 "$pid" 2>/dev/null && alive=1; done
    [[ "$alive" -eq 0 ]] && break
    sleep 0.1
  done
  rm -f "$pidfile"
  echo "killed $name (${#pids[@]} process(es))"
  exit 0
fi

if [[ "$action" == start ]]; then
  if pid=$(managed_pid "$home"); then
    echo "$name already running (pid $pid)"
    exit 0
  fi
  rm -f "$pidfile"
  if pid=$(serve_owner "$home"); then
    echo "$name already running (pid $pid, not started by pnpm agent; restart takes it over)"
    exit 0
  fi
  export EVE_AGENT="$agent"
  if [[ -n "$instance" ]]; then
    # The roster entry configures the run; a saved profile in its home
    # (instance.env) still wins, as for any start.
    export EVE_INSTANCE="$instance"
    [[ -z "$(roster_field "$instance" home)" ]] || export EVE_VOICE_HOME="$home"
    contact=$(roster_field "$instance" name)
    model=$(roster_field "$instance" model)
    [[ -z "$contact" ]] || export EVE_CONTACT_NAME="$contact"
    [[ -z "$model" ]] || export EVE_IDFON_MODEL="$model"
    # The model is compiled into the agent's build, which its instances share.
    built=$(python3 "$root/scripts/lib/eve-model.py" "$agent_dir")
    if [[ -n "$model" && -n "$built" && "$built" != dynamic && "$built" != "$model" ]] \
      && pgrep -f "$agent_dir/.output/server/index.mjs" >/dev/null 2>&1; then
      echo "$name needs $model, but agents/$agent is built for $built and other $agent" >&2
      echo "  instances serve from that build. Instances of one agent share one build" >&2
      echo "  (one model) until agent hosting step 5; stop them first." >&2
      exit 1
    fi
    export AGENCY_URL="${AGENCY_URL:-http://127.0.0.1:${AGENCY_PORT:-18777}}"
  fi
  mkdir -p "$home"
  nohup bash "$serve" >>"$logfile" 2>&1 </dev/null &
  pid=$!
  printf '%s\n' "$pid" > "$pidfile"
  sleep 0.5
  if ! managed_pid "$home" >/dev/null; then
    rm -f "$pidfile"
    echo "$name failed to start; see $logfile" >&2
    exit 1
  fi
  echo "started $name (pid $pid); log: $logfile"
else
  how=""
  if ! pid=$(managed_pid "$home"); then
    rm -f "$pidfile"
    if ! pid=$(serve_owner "$home"); then
      echo "$name is not running"
      exit 0
    fi
    how=" (it was not started by pnpm agent)"
  fi
  if stop_serve "$pid"; then
    rm -f "$pidfile"
    echo "stopped $name$how"
    exit 0
  fi
  echo "$name did not stop (pid $pid)" >&2
  exit 1
fi
