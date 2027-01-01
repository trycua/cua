# The live session

`cua-driver mcp --pid PID [--foreground]` serves one `computer` tool for one
authorized process. The desktop surface of bare `cua-driver mcp` serves the
same tool for the process `apps` selected; `live_select.md` covers that
switch. `State`, `Live::turn`, `Live::run_turn` and `Live::run_plan` in
`src/live/mod.rs`, and `Camera` in `src/live/camera.rs`, own it.
`live_session.tla` is the model, and this chart is drawn from it.

```mermaid
---
title: "A live session"
---
stateDiagram-v2
  s0: Idle
  s1: Ready (a view and the watch on its window)
  s2: Executing (a turn holds the consumed view)
  s3: Stopped
  [*] --> s0
  s0 --> s1: an observation mints a view
  s1 --> s1: an observation replaces the view
  s1 --> s2: a plan starts on the view
  s2 --> s2: every check passes, one input is sent
  s2 --> s0: a check refuses the next input, or the plan ends
  s0 --> s0: an observation fails and closes the watch
  s0 --> s3: Stop, or the process or its windows are gone
  s1 --> s3: Stop
  s2 --> s3: Stop mid-plan, or the process is gone
```

The chart leaves out the app and desktop changes, and the captures that a
check or a preview client asks for. They do not change the state.

## Where each state lives

| State | In the code |
|---|---|
| Idle | `State::Idle`. No view and no watch. |
| Ready | `State::Ready(View, Camera)`. The camera watches the view's window. |
| Executing | `State::Executing` while `Live::turn` owns the view and the camera. A Stop drops that turn and its camera aborts its capture. |
| Stopped | `State::Stopped`. The watch is closed and the preview is cleared. |

## Rules

EveryState checks these on `live_session.cfg` with deadlock checking
on, and all hold.

| Rule | Meaning |
|---|---|
| `ViewMatchesPhase` | A view exists exactly while Ready or Executing. |
| `ReadyIsWatched` | A Ready view's watch follows its window. |
| `StoppedIsClean` | Stopped leaves no view, watch or preview. |
| `PreviewFollowsWatch` | A published preview belongs to the watched window. |
| `IdentityBound` | No input reaches a process other than the one the session is bound to. |
| `StructureGuarded` | No input after a window opened or closed, or the target moved. |
| `SurfaceGuarded` | No coordinate input while a modal covers the window. |
| `AnchorGuarded` | Before the first input, the guarded pixels match the view at all planned targets. |
| `SingleUse` | A view starts at most one plan. |
| `NoFalseRefusal` | A title change, the plan's own input or a failed preview capture never refuses a valid plan. |

The model's window set excludes macOS sharing indicators and proven passive
popups. Unclassified windows and dialogs remain in the set.

The model's `pixels` represents the areas checked by the plan. Clicks,
point-targeted typing, hovers, and both ends of a drag check a 65×65 square
centered on each named point, clipped to the image, whether alone or mixed
with row, name, menu, or key actions. Scrolling checks matching image
dimensions and a fresh surface; a plan with no named points (such as scroll
alone, or scroll mixed with non-pixel actions) checks only image dimensions.
With `--features experimental-realtime`, push clients still require a
whole-frame match before any coordinate plan except scroll-only plans (scroll
and optional `expect`). A repaint outside the checked areas leaves `pixels`
unchanged.
When a static point crop differs only by a single narrow, vertically
contiguous caret-shaped bar, verification waits up to 1.2 s for the exact
original crop pixels to return before sending input; any other change or
timeout fails closed.
A change in image dimensions always invalidates the comparison.

A view's image must not predate what the window shows when the view is
returned, or the first check on it refuses a valid plan. A read takes the image
while it walks the tree, so when the window repaints during the read, the view
gets a new capture from the watch. A sampled window reports no repaints, so a
tree read after input always gets one. An app handles a drop after the release
was delivered. A turn that ends with a drag therefore first waits until the
window stays the same for 250 ms, for at most 1 s.

Each control configuration drops one rule of the code, and the named
invariant fails with a counterexample:

| Configuration | Drops | Fails |
|---|---|---|
| `live_session_no_pid.cfg` | the process identity check | `IdentityBound` |
| `live_session_no_structure.cfg` | the window list and geometry checks | `StructureGuarded` |
| `live_session_no_anchor.cfg` | the anchor check before the first input | `AnchorGuarded` |
| `live_session_no_surface.cfg` | the fresh frame before later inputs | `SurfaceGuarded` |
| `live_session_reuse.cfg` | single use of a view | `SingleUse` |
| `live_session_no_teardown.cfg` | closing the watch on Stop or a window switch | `StoppedIsClean` |
| `live_session_title_guard.cfg` | ignoring titles | `NoFalseRefusal` |
| `live_session_anchor_every.cfg` | the anchor on the first input only | `NoFalseRefusal` |
| `live_session_fault_ends_watch.cfg` | keeping the watch after a failed capture | `NoFalseRefusal` |
