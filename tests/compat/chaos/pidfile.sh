# Pid files that name one process, not whatever later got its number: next to
# <file> (the pid) is <file>.started (the process's start time). A pid file of
# an earlier run, or of a process that is gone, names nothing. Sourced by
# run-real.sh (bash) and the start commands it generates (sh).
started_at() {
  if [ -r "/proc/$1/stat" ]; then
    # Clock ticks since boot, after the "(name)" field: exact, unlike ps on Linux.
    sed 's/.*) //' "/proc/$1/stat" | cut -d' ' -f20
  else
    LC_ALL=C ps -p "$1" -o lstart= 2>/dev/null
  fi
}

record_pid() { # file, pid
  echo "$2" >"$1"
  started_at "$2" >"$1.started" || true
}

recorded_pid() { # file; prints the pid when that same process still runs
  local pid
  pid=$(cat "$1" 2>/dev/null) || return 1
  case "$pid" in ""|*[!0-9]*|0|1) return 1;; esac
  [ -s "$1.started" ] && [ "$(started_at "$pid")" = "$(cat "$1.started")" ] || return 1
  echo "$pid"
}
