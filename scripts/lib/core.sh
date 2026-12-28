# Sourced by idfon-sdk scripts after they set $root (this repo's root).
#
# idfon-sdk builds against a sibling idfon-core checkout (default
# ../idfon-core; set IDFON_CORE to use another). Both workspaces share core's
# target dir (.cargo/config.toml), so `idfon`, `idfond` and libiroh_c_ffi end
# up side by side in "$core_target/release" — the CLI auto-spawns the daemon from
# its own directory.
#
# Local keys: "$root/.env" (gitignored) holds KEY=VALUE lines (a leading
# `export ` and surrounding quotes are fine), e.g. AI_GATEWAY_API_KEY. The
# scripts read it; agents only inherit the environment. A variable already set
# wins. POSIX sh: most callers are #!/bin/sh.
if [ -r "$root/.env" ]; then
  while IFS= read -r dotenv_line || [ -n "$dotenv_line" ]; do
    dotenv_line=${dotenv_line#export }
    dotenv_key=${dotenv_line%%=*}
    [ "$dotenv_key" != "$dotenv_line" ] || continue
    case $dotenv_key in ''|[0-9]*|*[!A-Za-z0-9_]*) continue ;; esac
    dotenv_value=${dotenv_line#*=}
    case $dotenv_value in
      \"*\") dotenv_value=${dotenv_value#\"}; dotenv_value=${dotenv_value%\"} ;;
      \'*\') dotenv_value=${dotenv_value#\'}; dotenv_value=${dotenv_value%\'} ;;
    esac
    eval "dotenv_set=\${$dotenv_key+x}"
    [ -n "$dotenv_set" ] || export "$dotenv_key=$dotenv_value"
  done < "$root/.env"
  unset dotenv_line dotenv_key dotenv_value dotenv_set
fi
core="${IDFON_CORE:-$root/../idfon-core}"
if ! core="$(CDPATH= cd -- "$core" 2>/dev/null && pwd)"; then
  echo "idfon-core not found at ${IDFON_CORE:-$root/../idfon-core} (clone it beside idfon-sdk or set IDFON_CORE)" >&2
  exit 1
fi
core_target="$core/target"
# The CLI starts no daemon behind a script's back: a `status` poll before the
# script's own idfond listens would start a second one on its data dir. A
# script that wants the CLI to start the daemon sets IDFON_NO_AUTOSTART=0.
IDFON_NO_AUTOSTART=${IDFON_NO_AUTOSTART:-1}
export IDFON_NO_AUTOSTART
# Runs cargo inside idfon-core (core crates: idfond, iroh-c-ffi, idfon-mcp, …).
core_cargo() { (cd "$core" && cargo "$@"); }

# Waits until the daemon at a socket is in a group another daemon made:
# idfon_wait_group <idfon> <socket> <group id>
idfon_wait_group() {
  for _ in $(seq 1 150); do
    if "$1" --socket "$2" room list --json | jq -e --arg id "$3" '.result.rooms[]? | select(.id == $id)' >/dev/null; then
      return 0
    fi
    sleep 0.1
  done
  echo "FAIL: $2 is not in the group $3" >&2
  exit 1
}

# Relay selection has no default (idfon-core docs/relay-config.md): a process
# that binds an endpoint with no relay set fails, and n0's public relays are
# never used. Agents and servers use idfon's relays, from IDFON_RELAY_URLS in
# "$root/.env"; tests run a relay on loopback. List every idfon relay: an
# endpoint reaches a peer only through relays it lists itself, and phones home
# on the one closest to them (idfon-core docs/relay-config.md, "Several
# relays").
idfon_require_relay() {
  if [ -z "${IDFON_RELAY_URLS:-}" ]; then
    echo "error: no relay configured: set IDFON_RELAY_URLS in $root/.env (idfon's relays: https://relay.idfon.net:8443,https://icn.relay.idfon.net,https://ewr.relay.idfon.net)" >&2
    exit 1
  fi
  export IDFON_RELAY_URLS
}

# A relay on loopback for tests: iroh-relay --dev (plain HTTP, relay protocol
# v3), on a free port, never a public relay. Exports IDFON_RELAY_URLS, which
# wins over .env's. The relay exits with the calling script.
#
# The daemons and agents the script starts listen on 127.0.0.1 only too
# (IDFON_TEST_LOOPBACK, which cargo sets for its own tests), with no mDNS:
# otherwise the macOS firewall asks about each newly built one. A script that
# needs mDNS sets it to 0 after this (fanout-e2e.sh).
idfon_local_relay() {
  export IDFON_TEST_LOOPBACK=1
  if ! command -v iroh-relay >/dev/null 2>&1; then
    echo "error: iroh-relay not found (cargo install iroh-relay --version 1.7.0 --features server)" >&2
    exit 1
  fi
  local_relay_dir=$(mktemp -d "${TMPDIR:-/tmp}/idfon-relay.XXXXXX")
  local_relay_port=$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
  printf 'enable_relay = true\nenable_quic_addr_discovery = false\nenable_metrics = false\nhttp_bind_addr = "127.0.0.1:%s"\nrelay_urls = ["http://127.0.0.1:%s"]\n' \
    "$local_relay_port" "$local_relay_port" > "$local_relay_dir/relay.toml"
  local_relay_parent=$$
  (
    iroh-relay --dev --config-path "$local_relay_dir/relay.toml" > "$local_relay_dir/relay.log" 2>&1 &
    local_relay_pid=$!
    while kill -0 "$local_relay_parent" 2>/dev/null && kill -0 "$local_relay_pid" 2>/dev/null; do
      sleep 1
    done
    kill "$local_relay_pid" 2>/dev/null
    rm -rf "$local_relay_dir"
  ) < /dev/null > /dev/null 2>&1 &
  local_relay_tries=0
  until curl -s -o /dev/null "http://127.0.0.1:$local_relay_port/"; do
    local_relay_tries=$((local_relay_tries + 1))
    if [ "$local_relay_tries" -ge 50 ]; then
      echo "error: the local relay did not start:" >&2
      cat "$local_relay_dir/relay.log" >&2 2>/dev/null
      exit 1
    fi
    sleep 0.1
  done
  IDFON_RELAY_URLS="http://127.0.0.1:$local_relay_port"
  export IDFON_RELAY_URLS
}
