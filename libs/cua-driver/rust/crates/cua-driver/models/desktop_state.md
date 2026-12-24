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
  Restoring --> Watching: verified handback with late dialog check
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

## Choosing a desktop mode

The host selects a desktop policy for the request. On an isolated desktop,
foreground delivery borrows focus and hands it back. On a foreground desktop,
an action explicitly requesting background delivery still takes the guarded
route. Dispatch drains an earlier loan before direct input, even for the same
target. A direct action invalidates earlier activation watches. Cursor
visualization on that route requires an explicit session opt-in.

The `desktop_mode` model covers two actions on one target, either host policy,
three delivery choices, cursor opt-in, cancellation, user intervention and
a delayed compensation decision. It abstracts a native restore to admission
of the request, with no guarantee that the window manager will honor it.
The models below cover native loan lifecycle, events and timeouts separately.

EveryState and TLC reached 458 distinct states with no deadlocks. Seven
negative controls cover a wire override of host policy, skipping handback,
arming a foreground loan, drawing an unsolicited cursor, accepting a stale
watch, ignoring a user switch and sending after cancellation.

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
the application's reaction interval. A separate handback model
covers a dialog that arrives after the prior is already active again.
A second subscription check adds destruction after PID lookup fails and
menu end notifications from a previous owner of the same native id.
The final focus model includes a cleared selection and menu or modal
events carrying only the target window id. These exercise existing states
through additional transitions. A cleared selection invalidates a proof.
A menu or modal on the guarded window latches an interruption.
The idle clock revision pauses idle time while a worker is busy and
restarts it when the worker ends. The [observation checks](observation.md#verification)
re-ran the current focus, subscription and handback models and all 58
controls under both engines, including the idle clock revision.

| Model | Generated | Distinct | Depth | Invariants | Mutations |
| --- | ---: | ---: | ---: | ---: | ---: |
| Initial | 54,622 | 24,576 | 17 | 13 | 20 |
| Passive guard | 55,224 | 24,846 | 17 | 14 | 21 |
| Cancellation and redirect | 63,450 | 26,674 | 17 | 15 | 23 |
| Target proof and worker handoff | 114,181 | 41,846 | 17 | 15 | 26 |
| User selection during cleanup | 133,303 | 48,306 | 17 | 16 | 27 |
| Initial subscription | 7,867 | 3,578 | 14 | 5 | 7 |
| Pending background activation | 142,165 | 51,246 | 17 | 19 | 30 |
| Initial delayed-dialog readback | 1,253 | 583 | 9 | 10 | 12 |
| Admission with incomplete notifications | 161,317 | 51,246 | 17 | 19 | 33 |
| [Idle time between workers](desktop_state.tla) | 182,279 | 59,866 | 18 | 19 | 33 |
| [Subscription and frame ownership](desktop_watch.tla) | 173,075 | 77,598 | 14 | 6 | 10 |
| [Late dialog and a cleared selection](desktop_handback.tla) | 1,861 | 719 | 10 | 11 | 15 |

Each checker that ran finished each positive graph with an empty queue,
no deadlocks and no violations. Each mutation failed with exit 12 and the
named invariant. The first nine rows record development runs. The last
three are the current models, with 36 invariants and 58 controls in total.
Each negative configuration checks its model’s full set of invariants.

| Rule | Control suffix | Counterexample in the modified model |
| --- | --- | --- |
| MonotoneEpoch | skip_event | Publish a structural event without advancing the epoch. |
| FreshAtSend | skip_recheck | Check, receive a structural event, then use the old ticket. |
| FreshAtSend | reticket | Promote a geometry change without rechecking the target. |
| FreshAtSend | clear | Accept the previous focus proof after the native selection was cleared. |
| FreshAtSend | launder | Let an unrelated event revive a stale proof. |
| DamageIsNotDelivery | damage_receipt | Credit a repaint as delivery. |
| WallBound | reset_clock | Send twice with gaps below the idle limit and stay open at the wall limit. |
| IdleBound | heartbeat | Let two ticks elapse with no send and no busy worker and keep permission. |
| InterruptionLatched | steal, modal, disconnect | Remain ready after the corresponding native event. |
| InterruptionLatched | menu_pid, modal_pid | Ignore an event naming the target window when its PID was unavailable. |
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

One slot represents a focus or menu hint. An independent replay of the
full event prefix determines whether the latest owner should remain in
that slot. A destroy naming the same id can clear it after PID lookup
fails. A known different owner or id cannot. This is an invalidation
rule. A partial identifier never authorizes input.

| Rule | Control suffix | Counterexample in the modified model |
| --- | --- | --- |
| NoLostWake | late_arm, drop_wake | Publish between check and park, or after park, without a wake. |
| OrderedOrRefresh | partial, reverse | Deliver a truncated history on overflow or two events out of order. |
| ScopedFrames | foreign_frame | Advance an authorized subscription for a different producer. |
| StableActorAnchor | rebase | Treat a preview as the last observed view. |
| OnlyStructureChangesEpoch | paint_epoch | Invalidate a native proof on every repaint. |
| CurrentHint | need_pid | Keep stale metadata when the owner is unavailable at destruction. |
| CurrentHint | any_end | Clear a newer menu on a late end from a different owner. |
| CurrentHint | any_close | Clear the observed window when another window closes. |

### A modal after handback

A delayed GTK dialog took focus about 9 ms after Openbox had already
returned it to the prior app. A separate fixture delayed the dialog by
285 ms after the click and reproduced the failure for both a direct
action and an idle script. The handback model starts at readback, with
a confirmed or unconfirmed prior. A focus notification can arrive
between readback and the end of the cleanup callback. A confirmed
handback can leave an observation for 100 ms from the prior event.
The first new selection either consumes or retires that observation.
A fresh native check still has to prove the current dialog, ownership,
absence of intervening user input and safety of the prior. Only the
platform that can perform those checks opts in.

| Rule | Control suffix | Counterexample in the modified model |
| --- | --- | --- |
| ConfirmedFirst | unconfirmed | Start watching without a confirmed prior. |
| ReplayedOrRetired | miss_race, follow | Miss a selection during cleanup or follow another application. |
| PassiveDoesNotHold | pin | Keep the input lane while waiting. |
| AbsoluteExpiry | extend | Remain armed after the deadline. |
| OnlyOwnedModal | any_sibling | Compensate for an ordinary sibling or a different window. |
| NeverOverrideUser | override | Correct despite user input during cleanup. |
| PriorSafe | unsafe | Change focus with an unsafe prior or menu. |
| AtMostOnce | repeat | Issue a second late correction. |
| PromptModal | miss_modal, early_probe, drop_clear | Drop a timely dialog, give up before the WM publishes its selection or abandon the check on a temporary clear. |
| FreshReadback | guess_pending, guess_clear | Assume a pending or explicitly empty selection proves the WM has selected the dialog. |
| SwitchLatched | follow_return | Correct after a different window became active and focus returned to the dialog. |

On X11, `FocusIn` can precede the change to `_NET_ACTIVE_WINDOW`.
The first readback model allowed a pending read to settle or time out.
Once the feeder reported cleared selections, a GTK trace showed an
additional intermediate state. The dialog can have received focus while
Openbox briefly reports an empty active window. The revised model keeps
the same deadline through that interval. A timeout consumes the claim
without changing focus. A positive switch to another window permanently
disarms the correction, even if the original dialog reappears. No empty
selection can justify a restore or permit another input.

The model abstracts the grace period to a single expiry tick and allows
two intervening selections. A journal gap or successor consumes the
observation. An attempt records the restore request, independent of
whether the compositor subsequently confirms it. The original model
covers confirmation and the timeout outcome. This model cannot prove
that the platform exposes every transient or identifies input correctly.

## Reproduction

From the repository root, with EveryState on PATH, run the following.
The repository runner checks the TLC jar hash and the expected verdict in
each manifest row.

```bash
set -eu
skill=.cursor/skills/formally-verify-cua-driver
"$skill/scripts/check-models.sh" desktop_mode
"$skill/scripts/check-models.sh" desktop_state
"$skill/scripts/check-models.sh" desktop_watch
"$skill/scripts/check-models.sh" desktop_handback
while IFS=$'\t' read -r spec cfg expected; do
    case "$spec" in
        cua-driver/desktop_mode.tla|cua-driver/desktop_state.tla|cua-driver/desktop_watch.tla|cua-driver/desktop_handback.tla) ;;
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
each limit can independently expire. Idle time pauses while a worker is
busy and restarts when it ends. These are ordering abstractions.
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
