# Pid files that never kill a stranger and never block a start (bash).
#
# A pid file outlives its process: after a crash, a kill -9 or a reboot the
# pid it holds may name any process, including another agent's. Every use
# here checks that the process is alive and still runs the command it was
# started with (a glob on `ps -o command=`, plus its working directory when
# one is given), the way agent.sh checks serve.pid. A file that fails the
# check is stale: it is removed (and said so), never trusted.
#
#   . "$root/scripts/lib/pidfile.sh"
#   pidfile_pid FILE PATTERN [CWD]       # the live pid, or status 1
#   pidfile_clear FILE PATTERN [CWD]     # at start: stop a leftover, drop the file
#   pidfile_release FILE PID PATTERN [CWD]  # at exit: stop our own child

# pid_runs PID PATTERN [CWD]: PID is alive, its command line matches the glob
# PATTERN, and (when CWD is given and lsof can tell) it runs in CWD.
pid_runs() {
  local pid=$1 pattern=$2 cwd=${3:-} command dir real
  [[ "$pid" =~ ^[0-9]+$ && "$pid" -gt 1 ]] || return 1
  kill -0 "$pid" 2>/dev/null || return 1
  command=$(ps -p "$pid" -o command= 2>/dev/null || true)
  # shellcheck disable=SC2053  # PATTERN is a glob on purpose
  [[ -n "$command" && "$command" == $pattern ]] || return 1
  if [[ -n "$cwd" ]] && command -v lsof >/dev/null 2>&1; then
    dir=$(lsof -a -p "$pid" -d cwd -Fn 2>/dev/null | sed -n 's/^n//p' | head -1)
    real=$(cd "$cwd" 2>/dev/null && pwd -P || printf '%s' "$cwd")
    [[ -z "$dir" || "$dir" == "$cwd" || "$dir" == "$real" ]] || return 1
  fi
  return 0
}

# pidfile_pid FILE PATTERN [CWD]: prints the pid FILE holds while that
# process is the one it names.
pidfile_pid() {
  local file=$1 pid=""
  [[ -r "$file" ]] || return 1
  { read -r pid < "$file"; } 2>/dev/null || true
  pid_runs "$pid" "$2" "${3:-}" || return 1
  printf '%s' "$pid"
}

# Waits up to 5 s for PID to exit after TERM, then KILLs it if it still runs
# PATTERN.
pid_stop() {
  local pid=$1 pattern=$2
  kill -TERM "$pid" 2>/dev/null || return 0
  for _ in $(seq 1 50); do
    kill -0 "$pid" 2>/dev/null || return 0
    sleep 0.1
  done
  pid_runs "$pid" "$pattern" && kill -KILL "$pid" 2>/dev/null
  return 0
}

# pidfile_clear FILE PATTERN [CWD]: a start's cleanup. A process from an
# earlier run that still runs is stopped; a file naming anything else (a dead
# pid, a reused one) is only removed. Either way the start goes on.
pidfile_clear() {
  local file=$1 pattern=$2 cwd=${3:-} pid=""
  [[ -e "$file" ]] || return 0
  if pid=$(pidfile_pid "$file" "$pattern" "$cwd"); then
    echo "stopping $(basename "$file" .pid) left from an earlier run (pid $pid)" >&2
    pid_stop "$pid" "$pattern"
  else
    { read -r pid < "$file"; } 2>/dev/null || true
    echo "removed stale $(basename "$file") (pid ${pid:-none} is not ours)" >&2
  fi
  rm -f "$file"
}

# pidfile_release FILE PID PATTERN [CWD]: an exit's cleanup of a child this
# run started. Signals PID only while it still runs PATTERN, and removes FILE
# only while it still holds PID (a newer run may own it by now).
pidfile_release() {
  local file=$1 pid=$2 pattern=$3 cwd=${4:-} held=""
  [[ -n "$pid" ]] || return 0
  if pid_runs "$pid" "$pattern" "$cwd"; then
    kill -TERM "$pid" 2>/dev/null || true
  fi
  # Quiet when the file is already gone (the redirect fails before a
  # trailing 2>/dev/null would apply, hence the braces).
  { read -r held < "$file"; } 2>/dev/null || true
  [[ "$held" == "$pid" ]] && rm -f "$file"
  return 0
}
