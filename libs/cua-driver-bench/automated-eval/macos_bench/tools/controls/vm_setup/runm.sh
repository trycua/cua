#!/bin/bash
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

# usage: runm.sh RUNID BUILD(v47|v73) "TASKS..." PHASE1 PHASE2 BUDGET [extra run_bench args...]   (real model, token by fd)
RID=$1; X=$2; TASKS=$3; P1=$4; P2=$5; BUD=$6; shift 6
W=~/bench-work
rm -f $W/ctl_variant.json
ln -sfn main-$X/cua-main $W/cua-main; ln -sfn main-$X/cua-script $W/cua-script
export PATH=/opt/homebrew/bin:$PATH; zsh $W/tcc.sh $X >/dev/null 2>&1
cd $W/src/macos_bench
export CDB_BENCH_WORK=$W CDB_BENCH_DISPOSABLE=1 PYTHONPATH=$W/shim CTL_GATE_OFF=${CTL_GATE_OFF-1} CDB_CLAUDE_TOKEN_FILE=$W/.tok
python3.12 run_bench.py run --bench-v2 --condition background --no-park-pointer --no-recorder --allow-non-terminal \
  --arms cc-cua-driver-script --tasks $TASKS --phase1-runs $P1 --phase2-runs $P2 --run-id $RID \
  --build-dir $W/build --pins $W/pins-$X.json --budget-cap-usd $BUD "$@" > $W/$RID.log 2>&1
echo exit=$? >> $W/$RID.log
