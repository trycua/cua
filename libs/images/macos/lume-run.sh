# shellcheck shell=bash
# Sourced by build.sh, dev-image-gate.sh and live-input-gate.sh: start a
# detached `lume run` and end that same process again.
#
# `lume stop` is the normal way to stop a VM, but it cannot reach one when
# `lume serve` went away. The scripts then end the background `lume run`
# themselves. They must only ever end the process they started: a search for
# the VM's name in the process list also finds VMs whose names contain it.
LUME_RUN_PID="" LUME_RUN_START=""

# When a process started: tells it from a later one that got the same number.
# (Not its command line: lume starts through nohup, so that changes.)
lume_run_started() { ps -o lstart= -p "$1" 2>/dev/null; }

# start_lume_run LUME_RUN_ARGS...: `lume run ... --detach`, remembering the
# process lume reports ("Started 'vm' in the background (PID 123).").
start_lume_run() {
    local out
    LUME_RUN_PID="" LUME_RUN_START=""
    out="$(lume run --detach "$@")" || return
    LUME_RUN_PID="$(sed -n 's/.*(PID \([0-9][0-9]*\)).*/\1/p' <<<"$out")"
    [ -n "$LUME_RUN_PID" ] || { echo "lume run did not report its PID: $out" >&2; return 1; }
    LUME_RUN_START="$(lume_run_started "$LUME_RUN_PID" || true)"
}

# end_lume_run: ends the process start_lume_run started, if it still runs.
end_lume_run() {
    [ -n "$LUME_RUN_PID" ] && [ "$LUME_RUN_PID" -gt 1 ] && [ -n "$LUME_RUN_START" ] || return 0
    [ "$(lume_run_started "$LUME_RUN_PID" || true)" = "$LUME_RUN_START" ] || return 0
    kill "$LUME_RUN_PID" 2>/dev/null || true
}
