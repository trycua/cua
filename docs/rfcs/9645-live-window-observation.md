---
title: Live window observation for turn-based Cua Driver clients
authors:
  - injaneity
created: 2026-12-15
last_updated: 2026-12-16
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

On X11 a GTK tree exposes a toggle, edit and activation on the same cell.
The experimental host can request a specific expansion state or open a leaf.
Its private SDK tool uses the window input and OS security prompt checks.
It verifies the observed cell's identity and containing tree, checks the
current state before toggling, and reads back the result. Opening a leaf
returns an unverified receipt. Other platforms omit this action.

A native spreadsheet can contain far more rows than its visible tree.
On X11 a full actor view can include a bounded sample of visible nonempty
cells. Driver starts at the top left of the grid and advances by hit-tested
cell edges. It stops after 160 probes or 360 ms and omits the sample from
previews, queries and image-only views. A missing address says nothing about
the value in that cell. The sample has no authority to dispatch actions.

With foreground or private Xvfb input, the host offers cell addresses in
a view with one grid and one address field. A click on `"B2"` resolves
that cell through the native table. A numbered sheet tab is a separate
turn. Driver checks the selected tab, focuses the exact named cell and
requires the other field to confirm the address before allowing an edit. A click on
`{"name":"B2"}` still means a literal label. The prototype requires a GTK
table directly under a spreadsheet document. Browser grids and other
platforms keep their existing label semantics.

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

The prototype defaults to background input. Foreground delivery requires an
explicit host choice. The model cannot change it. Use the signed application
identity and the existing recording, capture consent and input checks on macOS.
Run Windows capture and input in the interactive user session. Test on a
disposable desktop with a visible way for the user to end the session.

| Platform | Repaint source | Limitation |
| --- | --- | --- |
| macOS | Window-scoped ScreenCaptureKit | A usable image is required before announcing a stream. System sharing indicators cannot become targets. |
| Windows | Windows Graphics Capture | A screen-region fallback cannot supply an isolated window view. |
| X11 | XDamage with automatic XComposite redirection | Refuse an incompletely painted backing store. A window manager can briefly raise a dialog before a stacking correction. |
| Wayland | Sampled SDK reads | Window identification, capture and input depend on the compositor. Report unavailable capabilities. |

macOS and Windows can fall back to explicitly reported sampling when authorized
window capture remains available. Sampling and bounded history can miss
transient states. Animated content can make a pixel guard reject valid input.
No observer can rule out a race between checking a target and delivering input.

Two Linux lab options require a separate decision before wider use. On X11,
desktop hover can move the desktop pointer and reveal content from other apps.
A separate Xvfb-only option creates a non-core XI2 pointer and keyboard on a
private display. The pointer can drag and make plain left clicks at exposed
points. A GTK button can hold an accessibility request open until the
dialog it creates has closed. The host can use the pointer when the
observed frame's hit test returns the same button at its current center
and the X server confirms the point is exposed. A hidden button can still
take its native action. Neither route retries a dispatched click.
The keyboard follows this pointer without changing the core focus.
Keys address the control currently selected in the app. A text replacement
in an eligible Chromium field checks internal focus, whole-field selection
and readback on the observed accessibility object. A fully covered window
cannot take private keyboard input. Adjacent short inserts and navigation
keys share the initial focus snapshot and a final settling period. Every
step still checks for a change and every stroke still verifies the target.
An app may ignore input or change focus in response.
When an edit changes desktop focus, the host interrupts the plan and reports
whether it could restore focus. Even a transient interruption counts as
interference. A switch to an unrelated app takes precedence.
The host must treat the whole display as disposable. Neither option is
necessary for the basic session.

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

Keep the experiment behind `experimental-live`. The ordinary MCP command,
generated bindings and service protocol need no change to opt out. Disable the
feature at build time to roll back. Consider a shared SDK interface only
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
- What memory and capture budgets are appropriate for real workloads, and
  should any lab-only input grants graduate to the SDK?

## Decision record

Awaiting a maintainer decision in [#9645](https://github.com/trycua/cua/issues/9645).
