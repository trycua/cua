# Verifying exact window activation

[The model](activation.tla) starts after the already-front shortcut in
`bring_to_front` misses. Request acceptance alone cannot confirm a window.
The shortcut itself still checks the native state on both sides of the
request. [Borrowed focus and handback](desktop_state.md) have separate
deadlines and checks.

```mermaid
stateDiagram-v2
  [*] --> Seeking
  Seeking --> Confirming: first exact read
  Confirming --> Seeking: miss or torn read
  Confirming --> Confirming: focus generation changed, restart
  Confirming --> Confirmed: corroborated for 20 ms or exact for 100 ms
  Seeking --> Expired: deadline
  Confirming --> Expired: deadline without stable evidence
```

`Activation::sample` in `cua-driver-core/src/desktop_state/exact_front.rs`
requires the process to be frontmost, the exact AX
window to have focus and the ordinary target window to be visible and
first among that process’s windows on its display. A change during a
multi-source read discards the sample. A new focus epoch starts a new run.

Two native reads at least 20 ms apart can confirm activation only when
a fresh exact focus notification follows the request boundary. The feed
must be connected, the notice must remain current with no intervening
structural change or open menu, and NSWorkspace, SkyLight and global
ordinary window order must agree on every read. In all other cases the
100 ms stability check remains. The worker wakes on a structural change
or the next 20 ms interval and stops after a 900 ms budget. An incomplete
candidate at timeout cannot produce `activated: true`.

The model uses one tick per 20 ms interval and shortens the deadline
to six intervals so it can explore a 100 ms run, a restart and timeout.
It collapses notifications between reads into their effect on the focus
generation and freshness. It checks the evidence at return. A later user
switch is outside this request. The terminal states have self-loops.

## Verification

EveryState 0.3.1 generated 7,640
states, reached 416 distinct states at depth 8 and left zero queued.
It exited 0 with all seven invariants satisfied and deadlock checking
on. All eight controls exited 12 on the named invariant.
The independent `run` and `proof` variables track the evidence across
focus changes, separate from the implementation’s candidate timer.

| Control configuration | Expected violation | Generated | Distinct |
| --- | --- | ---: | ---: |
| `activation_one_read.cfg` | `TwoReads` | 21 | 18 |
| `activation_trust_notice.cfg` | `NativeEvidence` | 9 | 8 |
| `activation_trust_cache.cfg` | `Corroborated` | 626 | 64 |
| `activation_trust_pid.cfg` | `Corroborated` | 482 | 58 |
| `activation_ignore_workspace.cfg` | `Corroborated` | 56 | 32 |
| `activation_ignore_bounce.cfg` | `TwoReads` | 429 | 65 |
| `activation_trust_timeout.cfg` | `TwoReads` | 5,815 | 332 |
| `activation_full_only.cfg` | `FastConfirmation` | 434 | 57 |

See [the verification commands](observation.md#reproduce) with
`activation.cfg` and `activation.tla`. The tests in
`exact_front.rs` exercise elapsed time, PID-only and stale notices, partial
native evidence, bounce and timeout. Those in
`platform-macos/src/tools/bring_to_front.rs` check what each native read shows.
