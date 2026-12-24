# Observing an action

[The model](observation.tla) covers the window report and admission of the
next input. A quiet macOS action can return after one comparison. A timer
cannot establish that an application will never open a window.

```mermaid
stateDiagram-v2
  [*] --> Dispatch
  Dispatch --> Checking: capture policy and arm protection
  Checking --> Checking: missed AX hit, one pointer fallback
  Checking --> Detached: quiet or skipped with time left
  Checking --> Returned: change, timeout or disabled
  Detached --> Returned: event, expiry or supersession
  Returned --> Done: check next target and send or refuse
```

## Runtime correspondence

- `Dispatch::macos_report` selects a plan once for the snapshot. Zero host
  timeout disables the report. Per-call `post_action_wait="none"` skips
  the comparison. Full pacing waits up to the smaller of 95 ms and the
  host deadline. Otherwise a live camera skips the comparison and direct,
  batch and script calls compare once. A skipped call reads the window
  list only to resolve a previous open.
- `Snapshot::report` compares the native list against the baseline. Full
  pacing rechecks on structural notifications and once at the deadline.
  For quiet reads, the cursor starts at the epoch **before** the last read
  so an open racing the read can still reach the next response.
  If an AX hit misses and the pointer fallback takes a new baseline,
  the final comparison replaces the first cursor but cannot renew the
  host deadline. The `first_read` control replays the earlier window.
- `focus_arbiter::detach` hands off the remaining suppression lease without
  retaining an input lane or starting a reader. A later action or intentional
  activation supersedes it. The separate process guard has a 50 ms grace.
- `ActionCursor` consumes the previous cursor once for the same caller and
  PID. Only events recorded before its original deadline qualify. The next
  baseline resolves an open or modal against the authorized PID and window
  ID before attaching `earlier_new_windows`. Other matching events can
  produce a text note. Neither path verifies a click.
- X11 foreground uses a separate client acknowledgement. With one, the
  comparison is immediate. Without one the default limit is 100 ms for
  direct and final steps or 65 ms for intermediate, script and live
  actions. Full pacing selects the host timeout. Focus and grab checks
  still apply. An acknowledgement or repaint cannot verify input.
- Fresh target checks can veto the next input even if the last report was
  skipped. [Desktop ownership](desktop_state.md) covers interruption and
  handback. [Live sessions](live_session.md) cover camera and view validity.

A foreground switch alone does not supply a late window identity. The
model uses one relevant event in the journal and a
background Mac call with a prior app. It assumes successful native reads.
It does not bound OS latency, promise that AX publishes every change or
model title settling. The explicit terminal self-loop represents completion.

## Verification

EveryState 0.3.1 (`c1544c8`) and TLC 2.19 (tla2tools 1.7.4) each ran
all 127 configurations in this directory, with one worker and deadlock
checking on. Each positive run exited 0 with no violations, no deadlocks
and an empty queue. The counts below agree across both engines.

| Configuration | Generated | Distinct | Depth | Controls |
| --- | ---: | ---: | ---: | ---: |
| `observation.cfg` | 37,136 | 13,514 | 6 | 17 |
| `activation.cfg` | 7,640 | 416 | 8 | 8 |
| `live_select.cfg` | 11,296 | 2,842 | 13 | 5 |
| `live_select_scoped.cfg` | 580 | 171 | 10 | 1 |
| `live_session.cfg` | 2,131,712 | 336,026 | 16 | 9 |
| `live_stream.cfg` | 91 | 23 | 5 | 9 |
| `desktop_state.cfg` | 182,279 | 59,866 | 18 | 33 |
| `desktop_handback.cfg` | 1,861 | 719 | 10 | 15 |
| `desktop_watch.cfg` | 173,075 | 77,598 | 14 | 10 |
| `daemon_lanes.cfg` | 23,987 | 8,481 | 25 | 10 |

All 117 controls matched the manifest in both engines. The 116 safety
controls exited 12 with their named invariant. The single liveness
control, `daemon_lanes_stuck.cfg`, exited 13 on `Progress`. The table
lists the first failure and counterexample search counts for each
observation control. [Activation](activation.md) lists its own controls.

| Control configuration | Expected violation | Generated | Distinct |
| --- | --- | ---: | ---: |
| `observation_always_batch.cfg` | `DirectPreserved` | 229 | 229 |
| `observation_credit_late.cfg` | `NoLateCredit` | 2,716 | 2,716 |
| `observation_ignore_full.cfg` | `FullPreserved` | 139 | 139 |
| `observation_ignore_grab.cfg` | `DeliveryBound` | 619 | 619 |
| `observation_ignore_timeout.cfg` | `HostDeadline` | 129 | 129 |
| `observation_lose_late.cfg` | `LateReported` | 2,716 | 2,716 |
| `observation_lose_scope.cfg` | `FastBound` | 131 | 131 |
| `observation_no_guard.cfg` | `TargetGuarded` | 2,707 | 2,707 |
| `observation_skip_focus.cfg` | `FocusChecked` | 594 | 594 |
| `observation_trust_damage.cfg` | `DamageIsNotEvidence` | 612 | 612 |
| `observation_drop_guard.cfg` | `GuardHeld` | 259 | 259 |
| `observation_leak_scope.cfg` | `ScopedReport` | 2,717 | 2,717 |
| `observation_renew_deadline.cfg` | `ScopedReport` | 2,719 | 2,719 |
| `observation_first_read.cfg` | `ScopedReport` | 16,864 | 8,766 |
| `observation_seal_late.cfg` | `LateReported` | 2,931 | 2,871 |
| `observation_skip_sample.cfg` | `CurrentSample` | 147 | 147 |
| `observation_wait_quiet.cfg` | `QuietReturns` | 147 | 147 |

## Reproduce

From this directory, run each engine against the same configuration.
Substitute any control from the tables for the positive configuration.
The repository manifest at `.cursor/skills/formally-verify-cua-driver/models.tsv`
pairs each configuration with its module and expected outcome.

```sh
everystate -workers 1 -config observation.cfg observation.tla
java -cp "$TLA2TOOLS" tlc2.TLC -workers 1 -config observation.cfg observation.tla
```
