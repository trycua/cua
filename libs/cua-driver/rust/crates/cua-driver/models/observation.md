# Observing an action

`observation.tla` models one dispatch through the next input check.
`live_session.tla` covers the view and camera that authorize a watched step.
The chart omits the operator switches and the terminal self-loop.

```mermaid
---
title: "When an action returns"
---
stateDiagram-v2
  s0: Dispatch
  s1: Check delivery and observe
  s2: Returned with a detached watch
  s3: Ready to check the next target
  s4: Done
  [*] --> s0
  s0 --> s1: carry the policy to the worker
  s1 --> s2: quiet report and time left
  s1 --> s3: change, deadline or disabled watch
  s2 --> s3: record a late change or end the watch
  s3 --> s4: next target safe or input refused
```

## Where each state lives

| State | In the code |
|---|---|
| Dispatch | Core resolves the host bounds, step role, active observer and macOS per-call wait. A watched step stays watched inside a one-step batch. |
| Checking | X11 `Activated::report` checks focus even at zero timeout. macOS `Snapshot` retains its suppression lease. |
| Detached | Only the remainder of the watch runs after the report. Another action can supersede it. |
| Returned | The next action can report a recent late change separately. |
| Done | Native target checks and live view checks still run before sending input. |

Direct and final reports have an 800 ms X11 or 300 ms macOS budget by
default. The watch itself lasts up to 800 or 1000 ms respectively. The host
timeout bounds the watch. Intermediate steps and script actions (whose
successor is unknown) cap the report at 100 ms. A camera uses the same cap
on X11 and detaches immediately on eligible macOS calls. Full pacing restores
the direct budget. Windows has no such poll.

The model assumes successful native reads and represents a sampled change
before handoff. It omits scheduling, polling gaps, title settling and other
delivery channels. A modal means a blocking surface detected by preflight.
A switch invalidates the live plan. A redraw can wake a read.

## Rules

EveryState and TLC reach 7,388 distinct states with deadlock checking on.
`TypeOK` checks the state domains. Each control drops one rule.

| Configuration | Drops | Fails |
|---|---|---|
| `observation_ignore_timeout.cfg` | the host deadline | `HostDeadline` |
| `observation_always_batch.cfg` | full direct and final budgets | `DirectPreserved` |
| `observation_ignore_full.cfg` | the full pacing switch | `FullPreserved` |
| `observation_lose_scope.cfg` | observer propagation into a single step | `FastBound` |
| `observation_skip_focus.cfg` | the synchronous X11 focus check | `FocusChecked` |
| `observation_ignore_grab.cfg` | the keyboard grab veto | `DeliveryBound` |
| `observation_trust_damage.cfg` | keeping redraws separate from evidence | `DamageIsNotEvidence` |
| `observation_lose_late.cfg` | reporting a detached change | `LateReported` |
| `observation_credit_late.cfg` | isolating late reports from delivery | `NoLateCredit` |
| `observation_no_guard.cfg` | the next target check | `TargetGuarded` |
