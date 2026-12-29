---
title: Live window observation for turn-based Cua Driver clients
authors:
  - injaneity
created: 2026-12-15
last_updated: 2026-12-18
status: review
discussion: https://github.com/trycua/cua/issues/9645
rfc_pr: https://github.com/trycua/cua/pull/9647
implementation:
  - https://github.com/trycua/cua/issues/9646
  - https://github.com/trycua/cua/pull/9647
supersedes:
superseded_by:
---

# Live window observation for turn-based Cua Driver clients

## Decision requested

Should Driver keep watching an authorized window between model calls, and what
authority should a client have when the app opens a dialog? The
[prototype](../../libs/cua-driver/examples/turn-based/README.md) tests this as a
feature-gated stdio command. An SDK session and default distribution remain open
decisions.

## Motivation

A user asks an agent to fill a form. The app opens a consent dialog while the
agent is working. A screenshot taken at the start of the turn cannot show it.
A second screenshot after the turn can miss a notification that came and went.
A user watching the task needs to see progress and be able to stop the next
action even while the model is waiting for its first result.

Driver already supports ordered steps, checks, and
[session-specific snapshots](4722-session-scoped-snapshots.md). The missing
pieces are bounded observation across calls and a way to distinguish what was
sent, what returned, and what the app showed.

## Goals and limits

- Reduce model calls per successful task while keeping background work
  undisturbed. Measure the whole interaction, including target selection.
- Let a viewer follow changes without consuming the actor's view or keeping
  capture alive. Allow interruption during a program.
- Work with a model that accepts ordinary text and image results. Model hosting,
  microphone and desktop audio, network transport, persistent recording and
  autonomous retries are outside this proposal.

## Proposed contract

**The host selects the process.** One private connection serves one actor.
An explicit PID grant covers the app's visible windows, including future
dialogs. At most one window is observed at a time. A complete, untied stacking
order can supply the initial view of the app's frontmost window. Otherwise
the actor chooses among multiple windows. After startup a unique new window can
become the next observation. When several appear, the actor must choose from
the list. Reordering windows cannot redirect a program. A window selector
cannot accompany actions. A second app needs
a separate grant. Bind the PID to the process present at session startup.
Before and after SDK calls, verify the kernel start time on Linux and macOS or
the original process handle on Windows. Discard results if identity is lost,
including preview images. In-flight effects can be unknown. A replacement app
requires a new session. An app can still cause effects outside its own windows.
These checks cannot isolate processes or eliminate races inside native calls.

**The viewer follows pixels.** A successful actor read starts a short capture
lease. A separate SDK session reads display-only images without walking the
accessibility tree. Native events are wakeups. A resource subscriber receives
coalesced notifications and reads the latest image on demand. The preview has
a sequence and age, never an input token. Only another actor view renews the
lease. The prototype retains four distinct consecutive frames in memory,
reports overwrites and limits each encoded frame to 3 MiB. A slow reader
cannot accumulate an unbounded queue. Capture stops on expiry or source loss.

**The actor gets a single-use view.** The `computer` tool returns current
pixels and numbered accessibility context. Long views prioritize named
controls, values and selected state over repeating coordinates. A caller can project the next
view to a text query, retaining native row numbers, or request pixels only.
A pixels-only view has no addressable rows even if the SDK retains a prior
snapshot. Field edits advertise separate properties for an integer row or
literal name and the text value. This preserves types in clients that coerce
mixed arrays to strings. An ambiguous numeric string still fails before input.

A program names its view and up to 12 actions or checks. Driver validates the program before starting,
routes each step through SDK authorization and delivery checks, and compares
the current window list, titles and bounds against the view. Coordinate
actions additionally require a fresh matching image. A stale target, failed
check or detected window change stops the remaining program. The next reply
can already contain the dialog, but the dialog never inherits the click
intended for its parent.

For blocks of text, a real keyboard dispatch can return while the app is
still processing input. The prototype checks the stream for a visible
response since that edit began. If none is observed within a bounded wait,
it reports the uncertain result and withholds subsequent actions. Repainting
does not verify the resulting text.

For keyboard workflows, the actor can type at an already verified insertion
point or address a specific field. Alongside navigation keys, the prototype
accepts four common application shortcuts for finding text, selecting all,
saving and undoing. Driver supplies their platform modifiers. An app can
rebind these keys. An exact menu path can reach commands without keyboard
input. On X11 the SDK can target an app's accessible menu tree without
opening it. Windows and macOS routes can activate a window, so the prototype
requires the foreground grant for menu paths on those platforms. Wayland
has no XID-based native menu route. The actor must confirm the effect.

**The SDK owns input.** The host compiles each action into an ordinary
`run_steps` call or an exact `invoke_menu` request. Hover uses the SDK’s
window-targeted `move_cursor` in background sessions. With an explicit
foreground grant the host maps the checked window pixel to the SDK’s desktop
target using window bounds and `get_screen_size`. The actor cannot supply a
desktop point or change delivery. A name always denotes a control label.
Platform adapters supply repaint notifications and retain the same delivery
rules for standard and live sessions.

Driver checks the window list between steps. It does not pause after each
edit to predict when a dialog might open. When the next decision depends on
a new window, the caller can end the batch with `wait_for: "window"`.
The host then polls the window list within a bounded wait. A visual wait
also wakes on a changed frame. Neither timeout proves the app is idle.

**The client can account for effects.** The result includes ordered step
receipts and a monotonic timeline. A capture begun before the call has a
negative offset. The first detected window change bounds when Driver noticed
it. Temporal proximity cannot prove causation. A successful dispatch can
leave the application unchanged. Use a check or independent app evidence to
verify the intended effect.

**Stop takes priority.** A second plan cannot queue behind the first.
An explicit stop during execution revokes the view and camera before sending
the partial receipt. The receipt distinguishes an unanswered dispatch from
steps never attempted. A cancellation or disconnect ends the session.
Output uses a bounded queue and a separate writer. A stalled client can
lose the receipt. A native operation already handed to the OS can finish
after cancellation. The caller must inspect the result before retrying.

## Platform and permission boundaries

The prototype defaults to background input and isolated window images.
The host can grant `--foreground` to allow focus changes, real pointer movement
and SDK screen crops of the window in actor views and supervisor previews.
These crops can show tooltips and other content overlapping the window,
including content from other apps. Keep the target unobscured on a disposable
desktop. The model cannot change the grant. Use the signed application
identity and the existing recording, capture consent and input checks on macOS.
Run Windows capture and input in the interactive user session. Test on a
disposable desktop with a visible way for the user to end the session.

| Platform | Repaint source | Limitation |
| --- | --- | --- |
| macOS | Window-scoped ScreenCaptureKit | A usable image is required before announcing a stream. System sharing indicators cannot become targets. |
| Windows | Windows Graphics Capture | A screen-region fallback requires foreground permission. Pixel actions require a capture matching the window geometry. |
| X11 | XDamage with automatic XComposite redirection | Refuse an incompletely painted backing store. A popup can require a composited image, which background sessions reject. |
| Wayland | Sampled SDK reads | Window identification, capture and input depend on the compositor. Report unavailable capabilities. |

macOS and Windows can fall back to explicitly reported sampling when authorized
window capture remains available. Sampling and bounded history can miss
transient states. Animated content can make a pixel guard reject valid input.
No observer can rule out a race between checking a target and delivering input.

A reported modal dialog blocks a new view of its parent. The host leaves
stacking and focus management to the desktop and ordinary SDK. An app can
still open a window, take focus or ignore input. A host must account for
those effects when evaluating background use.

## Alternatives and rollout

Two public designs illustrate the distinction between observing and acting.
The [Freefall Rust client](https://github.com/colonelpanic8/freefall/blob/328d4ecef4f530710a118eaa458852b2a309725d/src/session.rs#L307-L337)
filters commands by readiness and ID, then gates execution on capture freshness.
The [other Freefall project's Codex adapter](https://github.com/walidboulanouar/freefall/blob/98e1c3279f3461b33b78219e845ab64a439cf6e6/src/freefall/providers/chatgpt.py#L707-L750)
can deliver a complete tool call before the model finishes its turn.
Here the unit of work is a validated program bound to one view. A partial
model response cannot trigger input. Consuming the view prevents replay.
While the program runs, viewers can follow the app, see step receipts and
stop further work. This works over local stdio with an ordinary model client.

Existing `run_steps` calls remain appropriate for a predictable transition.
Polling between turns moves timing and resource management into every client.
Continuous video inference would require a suitable service and a different
privacy and bandwidth budget. A strictly window-only grant would require a
new authorization for a child dialog. This is a narrower alternative worth
testing against the process grant.

The live core ships in the default build. `cua-driver mcp --pid PID` serves
`computer` for one process. Without `--pid`, bare `cua-driver mcp` serves `apps`,
`computer` and the policy-listed `browser` and `recording` tools over the same
registry across all three OSes (direct on Linux/Windows, and stream-upgraded
inside the signed `CuaDriver.app` daemon on macOS so TCC attribution stays on
the app bundle). `--legacy-mcp` restores the full tool surface at runtime. Generated
bindings do not change. Only the frame push, the
structural interrupt and direct cursor motion stay behind the
`experimental-realtime` build feature. Consider a shared SDK interface only
after target identity, revocation, capture cost and consent are settled.

## Privacy and telemetry

An image can reveal personal information even inside a single window.
Observer access is sensitive. Treat all app content as untrusted. Do not
persist media or include app contents in telemetry. The local console can
discard its displayed image while supervision continues. Clients and model
services may retain images and text sent to them. End the session to revoke
further access.

## Acceptance evidence

1. Pair the existing MCP surface and live control in Cua Driver Bench using
   matching builds, tasks, seeds, model settings, prompts and display geometry.
   Report task success, full background passes under all eight A22 criteria,
   model turns or tool calls, and time on jointly successful pairs. Disclose
   the host's target selection advantage. Keep the experimental results
   separate from published arms.
2. Verify transient changes, overwritten frames, stale input, ambiguous
   controls, delayed dialogs, interruption and backpressure. Check app state
   independently of the tool result. Measure idle and active capture cost.
3. Prove native repaints on each advertised stream and test sampled behavior
   separately. Run the repository's canonical desktop matrix on the final
   candidate before promotion. Link evidence and remaining gaps from the PR.

## Open questions

- Should a host grant a single window, an app, or separately approve new
  windows? Should the host also verify the executable or its signing identity?
- What visible consent and local stop control should be required for a
  distributed build? Which native operations can still complete after Stop?
- What memory and capture budgets are appropriate for real workloads?

## Decision record

Awaiting a maintainer decision in [#9645](https://github.com/trycua/cua/issues/9645).
