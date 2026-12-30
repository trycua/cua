# The KILL RULE at run time: `run_sh` puts this in front of every script, so
# that `kill` signals only a process the scenario recorded when it started
# it. A record is `<name>.pid` (the PID) and `<name>.pid.started` (what
# `_chaos_started` printed for it then) in $CHAOS_DIR or $CHAOS_ROOT; it is
# the format of tests/compat/chaos/pidfile.sh. A PID alone is not enough:
# once the process is gone, the system gives its number to another one.

# When process $1 started; nothing when there is no such process.
_chaos_started() {
  if [ -r "/proc/$1/stat" ]; then
    # Clock ticks since boot, after the "(name)" field.
    sed 's/.*) //' "/proc/$1/stat" 2>/dev/null | cut -d' ' -f20
  else
    LC_ALL=C ps -p "$1" -o lstart= 2>/dev/null
  fi
}

# The process group of this script.
_chaos_group() {
  if [ -r "/proc/$$/stat" ]; then
    sed 's/.*) //' "/proc/$$/stat" | cut -d' ' -f3
  else
    ps -p "$$" -o pgid= 2>/dev/null | tr -d ' '
  fi
}

# A subshell, so that the script keeps its own variables and options.
_chaos_kill() (
  set +efu
  refuse() {
    echo "refusing 'kill $1': $2" >&2
    exit 97
  }
  sig=TERM
  case ${1-} in
    -l | -L) command kill "$@"; exit ;;
    -s | -n | --signal)
      sig=${2-}
      shift
      [ $# -eq 0 ] || shift
      ;;
    --signal=*) sig=${1#--signal=}; shift ;;
    # Every process, or a process group: refused below.
    -1 | --) ;;
    -[0-9]*) [ $# -eq 1 ] || { sig=${1#-}; shift; } ;;
    -[A-Za-z]*) sig=${1#-}; shift ;;
  esac
  [ "${1-}" != -- ] || shift
  case $sig in '' | *[!A-Za-z0-9]*) refuse "$sig" 'not a signal' ;; esac
  [ $# -gt 0 ] || { echo 'kill: no process given' >&2; exit 1; }
  group=$(_chaos_group)
  rc=0
  for pid in "$@"; do
    case $pid in
      # An empty or missing pid file: there is nothing to signal.
      '') echo 'kill: no process given' >&2; rc=1; continue ;;
      *[!0-9]* | 0* | 1) refuse "$pid" 'broad signal, or not a PID' ;;
    esac
    # A number past signed 32-bit max can wrap to a negative PID on 32-bit
    # pid_t truncation. Invert -le so a shell error on overflow fails closed.
    case $pid in
      ???????????*) refuse "$pid" 'broad signal, or not a PID' ;;
      ??????????)
        if ! [ "$pid" -le 2147483647 ] 2>/dev/null; then
          refuse "$pid" 'broad signal, or not a PID'
        fi
        ;;
    esac
    # Signal 0 only asks whether the process is there.
    if [ "$sig" = 0 ]; then
      command kill -0 "$pid" || rc=1
      continue
    fi
    if [ -z "$group" ] || [ "$pid" = "$group" ] || [ "$pid" = "$$" ] || [ "$pid" = "$PPID" ]; then
      refuse "$pid" 'it is the chaos run itself'
    fi
    now=$(_chaos_started "$pid")
    if [ -z "$now" ]; then
      echo "kill: $pid: no such process" >&2
      rc=1
      continue
    fi
    found=unrecorded
    for dir in "${CHAOS_DIR:-}" "${CHAOS_ROOT:-}"; do
      [ -n "$dir" ] || continue
      for file in "$dir"/*.pid; do
        [ -s "$file.started" ] && [ "$(cat "$file" 2>/dev/null)" = "$pid" ] || continue
        if [ "$(cat "$file.started")" = "$now" ]; then
          found=same
          break 2
        fi
        found=other
      done
    done
    case $found in
      same) command kill "-$sig" "$pid" || rc=1 ;;
      other) echo "kill: $pid: the recorded process is gone, another has its PID" >&2; rc=1 ;;
      *) refuse "$pid" 'no record of this process and its start time' ;;
    esac
  done
  exit "$rc"
)

# A refusal ends the script, so that `|| true` cannot hide it. A process that
# is gone is a failed `kill`, as usual.
kill() {
  _chaos_kill "$@" || case $? in
    97) exit 97 ;;
    *) return 1 ;;
  esac
}
