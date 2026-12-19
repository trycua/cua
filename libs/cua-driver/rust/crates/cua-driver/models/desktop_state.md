# Desktop epochs and borrowed focus

The point of no return is the native send. A successful preflight cannot
authorize a later send if an intervening event invalidated the target.
Revocation is immediate. Giving focus back is a separate operation because a
worker may still owe a button release or have input in the target's queue.

```mermaid
stateDiagram-v2
  [*] --> Ready
  Ready --> Checked: validate target
  Ready --> Revoked: stop, interruption or deadline
  Checked --> InFlight: send at the same epoch
  Checked --> Revoked: stale proof, stop, interruption or deadline
  InFlight --> Ready: worker returned
  InFlight --> Revoked: end, interruption or deadline
  Ready --> Watching: quiet background return
  Watching --> Released: superseded or expired
  Watching --> Revoked: delayed activation
  Revoked --> Restoring: drained and safe to restore
  Revoked --> Released: drained, no safe restore due
  Restoring --> Released: matching readback or explicit timeout
```

This projection combines reasons for revocation and omits events that stay
within a phase, including a worker draining after cancellation. Only the
terminal state has an explicit self-loop. A timeout releases the lane with
an unconfirmed outcome.

## Verification history

Both EveryState 0.3.1 and Java TLC 2.19 (tla2tools 1.7.4) ran with
deadlock detection enabled. The first run preceded the Rust implementation.
The second added passive background ownership. The third separates an
in-flight programmatic redirect from a user's switch and models the Stop
acknowledgement separately from revocation. The fourth focus model splits
out the recovery worker and distinguishes an unrelated event from an
invalidation. The fifth protects a current user selection, including a
user choosing the target of a background click. The subscription model
preceded the live wait changes. The sixth focus check models the
window manager processing an activation that began before the end of
the application's reaction interval.

| Model | Generated | Distinct | Depth | Invariants | Mutations |
| --- | ---: | ---: | ---: | ---: | ---: |
| Initial | 54,622 | 24,576 | 17 | 13 | 20 |
| Passive guard | 55,224 | 24,846 | 17 | 14 | 21 |
| Cancellation and redirect | 63,450 | 26,674 | 17 | 15 | 23 |
| Target proof and worker handoff | 114,181 | 41,846 | 17 | 15 | 26 |
| User selection during cleanup | 133,303 | 48,306 | 17 | 16 | 27 |
| [Pending background activation](desktop_state.tla) | 142,165 | 51,246 | 17 | 19 | 30 |
| [Subscription and frame ownership](desktop_watch.tla) | 7,867 | 3,578 | 14 | 5 | 7 |

Both checkers finished each positive graph with an empty queue, no
deadlocks and no violations. Each mutation failed with exit 12 and the
named invariant. The first five rows record development runs. The last
two are the current models, with 24 invariants and 37 controls in total.
Each negative configuration checks its model’s full set of invariants.

| Rule | Control suffix | Counterexample in the modified model |
| --- | --- | --- |
| MonotoneEpoch | skip_event | Publish a structural event without advancing the epoch. |
| FreshAtSend | skip_recheck | Check, receive a structural event, then use the old ticket. |
| FreshAtSend | reticket | Promote a geometry change without rechecking the target. |
| FreshAtSend | launder | Let an unrelated event revive a stale proof. |
| DamageIsNotDelivery | damage_receipt | Credit a repaint as delivery. |
| WallBound | reset_clock | Send twice with gaps below the idle limit and stay open at the wall limit. |
| IdleBound | heartbeat | Let two ticks elapse without sending and keep permission. |
| InterruptionLatched | steal, modal, disconnect | Remain ready after the corresponding native event. |
| InterruptionLatched | cancel, error | Remain ready when the request is cancelled or fails. |
| InterruptionLatched | retry | Cancel, observe the target again and resume the interrupted program. |
| NoLateInput | send_after_drop | Queue, cancel, then send from the surviving worker. |
| DrainBeforeCleanup | early_cleanup | Cancel a queued worker and clean up while it is still live. |
| DrainBeforeCleanup | forget_up | Start restoring while a recovery worker still owes a release. |
| RestoreOwed | forget_prior | Lose the saved foreground and release without requesting its return. |
| ProtectMenu | menu | Receive a menu event and restore over the menu. |
| ProtectPrior | unsafe_prior | Restore a closed or blocked prior window. |
| RespectUser | overrule_user | Take focus back after native user input selected another window during a loan. |
| MatchingConfirmation | wrong_event | Accept a focus notification naming a different window. |
| MatchingConfirmation | stale_ack | Reuse a prior match from before the restore request. |
| MatchingConfirmation | timeout_success | Report success on timeout. |
| BackgroundGuard | foreign | A user switches apps during background input and the guard overrides it. |
| BackgroundGuard | passive_redirect | After the caller returns, the passive guard follows a redirect into another app. |
| CancellationDrained | ack_busy | Acknowledge Stop while a native worker still owes cleanup. |
| RetiredGuardIsInert | reuse_guard | Revive a passive guard that expired or was superseded. |
| InFlightActivation | no_transit | Expire while the window manager is still processing a timely request. |
| MappingWindow | no_mapping | Forget the longer deadline for a window still being mapped. |
| PassiveBound | renew_watch | Stay armed past the final passive deadline. |

The second model covers a subscriber racing two authorized producers that
can reuse a window ID. A two-entry journal and up to three structural
changes force an overflow. Its reference log is unbounded within the graph.
The runtime keeps 128 structural events and coalesces repaint and cursor
updates. A gap requires a fresh snapshot. A frame belongs to its producer,
and only a new observation can replace the actor’s anchor.

| Rule | Control suffix | Counterexample in the modified model |
| --- | --- | --- |
| NoLostWake | late_arm, drop_wake | Publish between check and park, or after park, without a wake. |
| OrderedOrRefresh | partial, reverse | Deliver a truncated history on overflow or two events out of order. |
| ScopedFrames | foreign_frame | Advance an authorized subscription for a different producer. |
| StableActorAnchor | rebase | Treat a preview as the last observed view. |
| OnlyStructureChangesEpoch | paint_epoch | Invalidate a native proof on every repaint. |

## Reproduction

From the repository root, with EveryState on PATH, run the following.
The repository runner checks the TLC jar hash and the expected verdict in
each manifest row.

```bash
set -eu
skill=.cursor/skills/formally-verify-cua-driver
"$skill/scripts/check-models.sh" desktop_state
"$skill/scripts/check-models.sh" desktop_watch
while IFS=$'\t' read -r spec cfg expected; do
    case "$spec" in
        cua-driver/desktop_state.tla|cua-driver/desktop_watch.tla) ;;
        *) continue ;;
    esac
    log=$(mktemp)
    rc=0
    (cd libs/cua-driver/rust/crates/cua-driver/models &&
        everystate -workers 1 -config "$cfg" "$(basename "$spec")") >"$log" 2>&1 || rc=$?
    if [ "$expected" = pass ]; then
        test "$rc" = 0
        grep -F 'Model checking completed. No error has been found.' "$log"
        grep -F '0 states left on queue' "$log"
    else
        test "$rc" = 12
        grep -F "Error: Invariant $expected is violated." "$log"
    fi
    rm "$log"
done < "$skill/models.tsv"
```

## Boundary of the result

The focus model starts after native activation. It covers active foreground,
borrowed foreground and an armed background guard on one desktop lane.
There are up to two sends, two delivered structural events, a repaint and
two focus replies. An unrelated reply can precede the matching one. The
small clock uses three ticks for total time and two for idle time so that
each limit can independently expire. These are ordering abstractions.
The runtime uses monotonic clocks at admission and in the independent
deadline worker. An unrelated notification can advance a current ticket.
The separate validity bit in the model witnesses an intervening change even
when a mutated ticket is promoted to the latest epoch.

A separate clock for passive background cleanup has three cut points.
The application can queue an activation through the reaction interval
(220 ms). The window manager has another 100 ms to deliver it. A new
target window observed during the guard can extend the total to 900 ms.
These are absolute bounds from the last worker's completion. They add
no synchronous wait. A successor can retire the guard at any point.
Queueing is an environment action. The driver cannot tell an empty queue
from a busy one and must allow the transit interval in both cases.
Neither queueing nor expiry supplies evidence of activation. A delivered
event and a fresh owner check are still necessary. Delays beyond the
assumed intervals are outside the coverage guarantee.

The redirect event abstracts an in-flight background action followed by
an app switch with positive evidence of no new user input. In the background model a
third-party activation with unknown origin is a user switch. A current
selection with evidence of user input is protected in all modes, even
when it has the same PID as the target. The model assumes the adapter
can distinguish user intent from injected input. It does not verify that
timing-based classification on X11. A passive guard has no
authority to undo either kind of third-party activation. An affirmative
Stop receipt requires a drained worker. A timeout can report uncertainty.

The model assumes serialized publication and send admission, trustworthy
native reads and an eventual opportunity to drain. It checks safety and
deadlock freedom in this finite graph. It cannot guarantee scheduler
latency, OS event completeness, focus restoration against a nonresponsive
window manager, detection of a future menu, or delivery to the application.
The live-session model covers view and PID validation. The native harness
must check application state, timing, cleanup and attribution separately.
