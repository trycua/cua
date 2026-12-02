#!/usr/bin/env bash
# macOS lane of verify-cua-driver: runs the canonical Lume guest matrix
# (libs/cua-driver/tests/runners/macos-lume/run-all.sh) through the maintainer
# host's installed lume-e2e wrapper. See ../macos-lume.md.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../../.." && pwd)"
LUME_E2E="${LUME_E2E:-$HOME/.local/bin/lume-e2e}"
# Virtualization.framework runs at most two macOS guests per host, counting
# guests started outside lume-e2e's run.lock (libs/lume Handlers.swift).
MAX_MACOS_GUESTS=2
usage() {
  echo 'usage: verify-macos.sh [--source CLEAN_CHECKOUT] focus <registered-cell> | full [--standalone-browser] | doctor' >&2
  exit 2
}
# Prints the running macOS guests from `lume ls -f json`, one per line.
# Prints nothing, with a note on stderr, when lume cannot be read.
running_macos_guests() {
  local json
  if ! json="$(lume ls -f json 2>/dev/null)"; then
    echo 'note: could not list Lume VMs; host macOS guest limit not checked' >&2
    return 0
  fi
  printf '%s' "$json" | python3 -I -c '
import json, sys
try:
    vms = json.load(sys.stdin)
except ValueError:
    sys.stderr.write("note: unreadable lume ls output; host macOS guest limit not checked\n")
    sys.exit(0)
for vm in vms if isinstance(vms, list) else []:
    if str(vm.get("status", "")).lower() == "running" and str(vm.get("os", "")).lower() == "macos":
        print(vm.get("name", "?"))
'
}
# Exits 2 with the blocked reason when the host is at its macOS guest limit.
block_if_guest_limit() {
  local guests
  guests="$(running_macos_guests)"
  [[ -n "$guests" ]] || return 0
  local count
  count="$(printf '%s\n' "$guests" | wc -l | tr -d ' ')"
  if (( count >= MAX_MACOS_GUESTS )); then
    echo "blocked: host limit of $MAX_MACOS_GUESTS running macOS guests reached ($(printf '%s\n' "$guests" | paste -sd, - | sed 's/,/, /g')) $1" >&2
    exit 2
  fi
}
SOURCE="$ROOT"
if [[ "${1:-}" == --source ]]; then
  [[ $# -ge 2 ]] || usage
  SOURCE="$(cd "$2" && pwd)"
  shift 2
fi
MODE="${1:-}"
shift "$(( $# > 0 ? 1 : 0 ))"
args=()
case "$MODE" in
  focus) [[ $# == 1 ]] || usage; args=(--focus-cell "$1") ;;
  full) [[ $# == 0 || "$*" == --standalone-browser ]] || usage; args=("$@") ;;
  doctor) [[ $# == 0 ]] || usage ;;
  *) usage ;;
esac
[[ "$(uname -s)" == Darwin ]] || { echo 'macOS lane runs on the Lume host only' >&2; exit 2; }
[[ -x "$LUME_E2E" ]] || {
  echo "no lume-e2e wrapper at $LUME_E2E; on another Mac follow libs/cua-driver/tests/runners/macos-lume/README.md by hand" >&2
  exit 2
}
"$LUME_E2E" --doctor
block_if_guest_limit 'before cloning; wait for one to stop'
[[ "$MODE" == doctor ]] && exit 0
SHA="$(git -C "$SOURCE" rev-parse HEAD)"
if [[ -n "$(git -C "$SOURCE" status --porcelain --untracked-files=normal)" ]]; then
  echo "source $SOURCE is dirty; commit or use a clean worktree at the SHA under test" >&2
  exit 2
fi
if [[ "$MODE" == focus ]] && ! git -C "$SOURCE" cat-file -e "$SHA:scripts/ci/macos/appkit-cells.tsv" 2>/dev/null \
  && [[ "${args[1]}" == macos-appkit-* ]]; then
  echo "$SHA has no scripts/ci/macos/appkit-cells.tsv, so AppKit cells cannot run focused; use: full" >&2
  exit 2
fi
echo "Source: $SOURCE at $SHA"
# The wrapper prints evidence=<run dir> before cloning and result.json at the end.
log="$(mktemp -t verify-macos.XXXXXX)"
trap 'rm -f "$log"' EXIT
set +e
"$LUME_E2E" --source "$SOURCE" --sha "$SHA" ${args[@]+"${args[@]}"} 2>&1 | tee "$log"
status=${PIPESTATUS[0]}
set -e
(( status == 0 )) && exit 0
# A guest started outside run.lock after the check above can still take the
# last slot; then `lume run` fails and the wrapper reads the worker as
# "stopped during boot". Name the limit instead of a boot failure.
if grep -qiE 'number of virtual machines exceeds the limit|maximum supported number of active virtual machines|host limit of [0-9]+ running macOS guests' "$log"; then
  echo "blocked: host limit of $MAX_MACOS_GUESTS running macOS guests reached while the worker booted; this is not a boot failure" >&2
  exit 2
fi
if grep -q 'stopped during boot' "$log"; then
  block_if_guest_limit 'when the worker stopped during boot; this is not a boot failure'
fi
exit "$status"
