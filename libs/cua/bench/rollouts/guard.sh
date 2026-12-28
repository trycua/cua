#!/usr/bin/env bash
# Perf guard for RL-rollout Spaces (headless gVisor containers): cold start,
# warm-pool claims, idle cost and a rollout-shaped load, through the SDK
# (`rollout_bench`) and a daemon of its own. Writes $OUT/guard.json and checks
# it with check.py against invariants and, for a host with a committed
# baseline (baseline/<BENCH_HOST>.json), a 1.5x threshold.
#
#   CUA=... ROLLOUT_BENCH=... BENCH_HOST=linux-arm64-ci bash guard.sh
#
# Env: CUA, ROLLOUT_BENCH (binaries), OUT (default ./guard-out), RUNTIME
# (default gvisor), IMAGE (default ghcr.io/trycua/linux:24.04-slim), N_ROLL
# (sandboxes in the rollout, default 32), BENCH_HOST (baseline key).
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CUA=${CUA:-cua}; RB=${ROLLOUT_BENCH:-rollout_bench}
OUT=${OUT:-$PWD/guard-out}; RUNTIME=${RUNTIME:-gvisor}
IMAGE=${IMAGE:-ghcr.io/trycua/linux:24.04-slim}; N_ROLL=${N_ROLL:-32}
mkdir -p "$OUT"
# Cold creates: no Space kept ready in the background while they are timed
# (pool.auto, gVisor warm restore, Warm start's prepared Linux Space).
export DO_NOT_TRACK=1 CUA_TELEMETRY=0 CUA_POOL_AUTO=off CUA_GVISOR_WARM=0 CUA_WARM_START=0
export CUA_HOME=${CUA_HOME:-$(mktemp -d)}
ulimit -n 65536 2>/dev/null || true
# Foreground in the background: on a Mac with the Cua Spaces app installed a
# bare `daemon start` hands off to the app's bundled daemon, not this build.
daemon_started=0
daemon_ready=0
cleanup() {
  if [ "$daemon_ready" -eq 1 ]; then
    "$RB" delete --prefix g- --conc 16 >/dev/null 2>&1 || true
  fi
  if [ "$daemon_started" -eq 1 ]; then
    "$CUA" daemon stop >/dev/null 2>&1 || true
  fi
}
trap cleanup EXIT
if ! "$CUA" daemon status >/dev/null 2>&1; then
  daemon_started=1
  "$CUA" daemon start --foreground >"$OUT/daemon.log" 2>&1 &
  for _ in $(seq 1 100); do "$CUA" daemon status >/dev/null 2>&1 && break; sleep 0.2; done
fi
"$CUA" daemon status >/dev/null
daemon_ready=1
K=(--image "$IMAGE" --kind container --runtime "$RUNTIME" --cpus 1 --memory-mb 1024)
r_all() { "$RB" "$@" 2>>"$OUT/stderr.log" | tee -a "$OUT/raw.jsonl" | grep '"summary":true'; }
r() { r_all "$@" | tail -1; }
# The first create pulls the image (and on a Mac boots the runtime VM).
r create --prefix g-w- --n 1 "${K[@]}" --headless --label warmup >/dev/null
desktop=$(r create --prefix g-d- --n 3 "${K[@]}" --label desktop)
serial=$(r create --prefix g-s- --n 10 "${K[@]}" --headless --label headless-serial)
batch=$(r create --prefix g-b- --n 16 --conc 16 "${K[@]}" --headless --label headless-b16)
keep=$(r create --prefix g-r- --n "$N_ROLL" --conc 16 "${K[@]}" --headless --keep --label keep)
# Idle cost: CPU of a headless Space's cua-spacesd over 5 s (no display, so no
# desktop services polling).
# shellcheck disable=SC2016
idle=$("$CUA" sb exec g-r-0 'P=1; a=$(awk "{print \$14+\$15}" /proc/$P/stat); sleep 5; b=$(awk "{print \$14+\$15}" /proc/$P/stat); echo $(( (b-a) * 100 / (5 * $(getconf CLK_TCK)) ))')
rollout=$(r rollout --prefix g-r- --steps 20 --label rollout)
"$RB" delete --prefix g-r- --conc 16 >/dev/null 2>&1
pool=$(r_all pool --name gpool --n 16 --prefix g-p- "${K[@]}" --headless --label pool)
DESKTOP="$desktop" \
SERIAL="$serial" \
BATCH="$batch" \
KEEP="$keep" \
ROLLOUT="$rollout" \
POOL="$pool" \
IDLE="$idle" \
N_ROLL="$N_ROLL" \
python3 - "$HERE" "$OUT/guard.json" <<'PY'
import json, os, sys

sys.path.insert(0, sys.argv[1])
from check import build_guard

out = build_guard(
    desktop=os.environ["DESKTOP"],
    serial=os.environ["SERIAL"],
    batch=os.environ["BATCH"],
    keep=os.environ["KEEP"],
    rollout=os.environ["ROLLOUT"],
    pool=os.environ["POOL"],
    idle=os.environ["IDLE"],
    n_roll=int(os.environ["N_ROLL"]),
)
with open(sys.argv[2], "w", encoding="utf-8") as fh:
    json.dump(out, fh, indent=2)
print(json.dumps(out, indent=2))
PY
BASE="$HERE/baseline/${BENCH_HOST:-none}.json"
if [ -f "$BASE" ]; then
  python3 "$HERE/check.py" "$OUT/guard.json" --baseline "$BASE"
else
  echo "no baseline for host ${BENCH_HOST:-(unset)}: checking the invariants only"
  python3 "$HERE/check.py" "$OUT/guard.json"
fi
