# Selecting the live app

`cua-driver mcp --pid PID` binds `computer` to one process at startup. Bare
`cua-driver mcp` on a runtime it owns serves the desktop surface instead:
`apps({"select":PID})` chooses the process and `computer` acts on it.
`Live::bind` and `Live::turn` in `src/live/mod.rs`, `src/live/apps.rs`,
`Target` in `src/live/target.rs` and the in-flight Stop and cancellation in
`src/live/transport.rs` own it. `live_select.tla` is the model, and this chart
is drawn from it.

```mermaid
---
title: "Which process computer acts on"
---
stateDiagram-v2
  s0: Stopped (nothing usable)
  s1: Idle (a process is selected)
  s2: Ready (a view of the selected process)
  s3: Executing (a plan on that view)
  s4: Ended
  [*] --> s0: desktop surface
  [*] --> s1: --pid
  s0 --> s1: apps selects a process
  s1 --> s1: apps selects another process
  s2 --> s1: apps selects another process
  s1 --> s2: computer verifies the process and mints a view
  s2 --> s2: computer replaces the view
  s2 --> s3: a plan names the current view
  s3 --> s1: the plan ends
  s1 --> s0: Stop, or the process is gone
  s2 --> s0: Stop, or the process is gone
  s3 --> s0: the process is gone, or a desktop Stop or cancellation
  s3 --> s4: a --pid Stop or cancellation
  s0 --> s4: end of input
  s1 --> s4: end of input
  s2 --> s4: end of input
  s3 --> s4: end of input
```

`live_session.tla` owns the checks inside a plan on one process: structure,
anchor, surface and single use. `live_stream.tla` owns the push stream. Here
the desktop can give an exited process's PID to an unrelated one, a view
belongs to the process selected when it was minted, and the client may send a
plan composed on any view it has seen.

## Rules

EveryState and TLC check these on `live_select.cfg` (the desktop surface) and
`live_select_scoped.cfg` (`--pid`) with deadlock checking on, and all hold.

| Rule | Meaning |
|---|---|
| `ViewMatchesPhase` | A view exists exactly while Ready or Executing. |
| `StoppedIsClean` | Stopped and Ended leave no view, watch or preview. |
| `ViewOfTarget` | A view always belongs to the selected process. |
| `NoFrameLeak` | The published preview never shows a process other than the selected one. |
| `NoCrossApp` | Every input carries out a plan composed on its own view's process. |
| `IdentityBound` | Every input reaches the selected process, not a later holder of its PID. |
| `NoLateInput` | No input after a Stop or cancellation of its call. |
| `ScopeLocked` | `--pid` never changes the process. |

Each control configuration drops one rule of the code, and the named
invariant fails with a counterexample:

| Configuration | Drops | Fails | Counterexample |
|---|---|---|---|
| `live_select_keep_view.cfg` | discarding the view when `apps` selects another process | `ViewOfTarget` | select 1, observe 1, select 2: the view of 1 survives |
| `live_select_keep_preview.cfg` | clearing the preview on a switch | `NoFrameLeak` | select 1, observe, publish a frame, select 2: process 1's frame is still published |
| `live_select_reset_ids.cfg` | view ids that never restart | `NoCrossApp` | select 1, observe view 1, select 2, observe view 1 again, submit the plan composed on process 1's view 1: its input reaches process 2 |
| `live_select_no_recheck.cfg` | the identity check before each input | `IdentityBound` | select 1, observe, the PID passes to a new process, submit: the input reaches the new process |
| `live_select_scoped_select.cfg` | refusing `apps` with `--pid` | `ScopeLocked` | `--pid 1`, select 2 |
| `live_select_cancel_continues.cfg` | dropping the running call on a desktop Stop or cancellation | `NoLateInput` | select, observe, submit, cancel, an input is still sent |
