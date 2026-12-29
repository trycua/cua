#!/bin/bash
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

# usage: runv.sh VARIANT RUNID BUILD(v47|v73) [TASK] [PHASE1] [PHASE2] [extra run_bench args...]
V=$1; RID=$2; X=$3; TASK=${4:-IR-01}; P1=${5:-1}; P2=${6:-0}; shift $(( $# < 6 ? $# : 6 ))
W=~/bench-work
echo "{\"variant\": \"$V\"}" > $W/ctl_variant.json
ln -sfn main-$X/cua-main $W/cua-main; ln -sfn main-$X/cua-script $W/cua-script
export PATH=/opt/homebrew/bin:$PATH; zsh $W/tcc.sh $X >/dev/null 2>&1
cd $W/src/macos_bench
export CDB_BENCH_WORK=$W CDB_BENCH_DISPOSABLE=1 PYTHONPATH=$W/shim CTL_GATE_OFF=${CTL_GATE_OFF-1}
python3.12 run_bench.py run --bench-v2 --condition background --no-park-pointer --no-recorder --allow-non-terminal \
  --arms cc-cua-driver-script --tasks $TASK --phase1-runs $P1 --phase2-runs $P2 --run-id $RID \
  --build-dir $W/build --pins $W/pins-$X.json --no-model-preflight --claude-bin $W/ctl/claude-ctl "$@" > $W/$RID.log 2>&1
echo exit=$? >> $W/$RID.log
echo $V > $W/runs/$RID/ctl_variant.txt
