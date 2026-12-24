# Local daemon sessions

One authenticated connection owns both the control stream and a read-only
view of a private ring. A second command can finish while the first runs.
Receipts carry the request ID. Receipts and events share one sequence in
emission order. The transport never waits for a missing earlier reply.
An interrupt retires an in-flight action before its next dispatch. It cannot
undo an input the OS already accepted.

## Reproduce

From the repository root, run the manifest checker with the pinned
`tla2tools.jar` v1.7.4 (TLC 2.19).

```sh
bash .cursor/skills/formally-verify-cua-driver/scripts/check-models.sh daemon_lanes
```

With EveryState 0.4.12 on PATH, run the same manifest rows. Check the
specific verdict as well as the exit status. Both tools check deadlocks by
default.

```sh
set -eu
registry=.cursor/skills/formally-verify-cua-driver/models.tsv
while read -r spec cfg expected; do
  [ "$spec" = cua-driver/daemon_lanes.tla ] || continue
  status=0
  log=$(cd libs/cua-driver/rust/crates/cua-driver/models &&
        everystate -config "$cfg" daemon_lanes.tla 2>&1) || status=$?
  case "$expected" in
    pass) test "$status" = 0 && echo "$log" | grep -F 'No error has been found' ;;
    Progress) test "$status" = 13 && echo "$log" | grep -F 'Temporal property Progress was violated' ;;
    *) test "$status" = 12 && echo "$log" | grep -F "Invariant $expected is violated" ;;
  esac || { echo "$log"; exit 1; }
done < "$registry"
```

## Scope and results

Both checkers explored 8,481 distinct states to depth 25, with no deadlock,
safety violation or liveness violation on the unmutated protocol. Both
found each of the following counterexamples.

| Mutation | Property | Failure |
| --- | --- | --- |
| skip_auth | Authenticated | A rejected peer gets a mapping. |
| leak | Clean | The surviving endpoint retains a handle after cleanup. |
| reorder | Ordered | A push reuses the previous output sequence. |
| queue_stop | StopReady | A frame write or read delays a decoded interrupt. |
| fifo | Independent | The probe waits for the action. |
| late | NoLateReceipt | A cancelled action can still finish successfully. |
| wait_reader | WriterReady | A reader holding frame 1 prevents writing frame 3. |
| wrong_slot | DropOldest | Frame 3 evicts frame 2 instead of frame 1. |
| no_recheck | Coherent | A reader starts on frame 1, copies the first word of frame 3 and the second of frame 1, then accepts both. |
| stuck | Progress | Peer loss with a pending action leaves the survivor waiting indefinitely. |

The model includes one action, one probe, two notifications, two slots,
three publications and arbitrarily interleaved two-word reads. Generation
zero abstracts all in-progress writes. Stop and matching cancellation share
a transition. It counts one terminal interruption, including when an edge
adapter suppresses a cancelled reply. Identity and sequence reuse across
sessions are outside the model. The OS reclaims the dead process's handles.
Weak fairness assumes the survivor runs, a writer gets CPU and a dispatched
operation eventually returns or is interrupted. The checks start at decoded
commands and atomic word accesses. They do not establish kernel scheduling
latency, memory ordering on a CPU, authentication implementation, or Rust
memory safety. The driver tests cover those implementation boundaries.
