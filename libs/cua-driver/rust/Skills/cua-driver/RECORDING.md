# Recording

Record only when the user requests it. Start `cua-driver mcp --legacy-mcp` for
the tools below. Keep the recording controls and actions on one persistent
connection as described in [RUNTIME.md](RUNTIME.md). When the actions
pass a `session` label, you may pass the same label to `start_recording`.
`stop_recording` and `get_recording_state` do not accept `session`.

## Start, observe, stop

These are tool calls on that connection, not separate CLI invocations:

```text
get_recording_state({})
start_recording({"output_dir":"/absolute/run-dir/trajectory","record_video":true})
get_recording_state({})
# Run the authorized workflow and verify every action.
stop_recording({})
get_recording_state({})
```

Choose an unused output directory: turn numbering restarts at 1. Video is
off by default; explicitly set `record_video:true` when requested. Inspect
`video_active` and `last_error`, not just the successful tool status. Per-turn
capture may continue even when video initialization failed.

A recording keeps only its owner's actions. With a `session` label, it keeps
that session's calls. Without one, it keeps every call on the connection that
started it, including calls that pass a `session` label. Calls from other
connections, including one-shot `cua-driver <tool>` processes, and
`start_session` / `end_session` write no turns. A recording started with CLI
`cua-driver recording start` has no owning session and records every
session's actions.

There is still one recorder per runtime. Manual `stop_recording` stops
whichever recording is active, regardless of its starting session. Do not
start over or stop another run's recording. If a recorder is already active,
coordinate with its owner rather than taking it over.

Stop and inspect `last_video_path` before ending the connection. A disconnect
can tear down owned recording; a runtime restart loses in-memory state.
Confirm the expected files exist, inspect images, and decode the finalized
video before claiming success. A file path alone does not prove a playable
or correctly scoped recording.

CLI `recording start|status|stop` commands also exist, but do not form a
session-preserving action loop by themselves. Inspect their help rather than
assuming the convenience command supports every raw-tool argument.

## Platform boundaries

- macOS video uses ScreenCaptureKit/SCRecordingOutput (macOS 15+), under the
  responsible runtime's grant. Permission status is not proof of live capture.
- Windows video covers every monitor and needs ffmpeg; the runtime must be in
  the interactive desktop session.
- Linux X11 video covers the X screen and needs ffmpeg. Native Wayland routes by
  compositor: GNOME uses the trusted Shell helper frames, wlroots compositors use
  `wf-recorder`, and compositors without wlr-screencopy (KDE/KWin) use the
  xdg-desktop-portal ScreenCast, which needs the PipeWire client library
  (`libpipewire-0.3-0`) and a one-time monitor grant in the portal dialog; see
  [LINUX.md](LINUX.md).
  A successful desktop PNG does not establish video availability.

## What each turn folder contains

Each action writes to `turn-NNNNN/` (five-digit zero-padded counter):

- `before_state.json` and `after_state.json`: application accessibility
  state immediately before and after the action. They carry the same
  `tree_markdown` and `element_count` shape as `get_window_state`. Each walk
  is bounded by `start_recording`'s `state_timeout_ms` (default 1000, like
  `get_window_state`'s `timeout_ms`). A walk that runs out of time keeps the
  partial tree, and `evidence.json` marks that phase `truncated` with
  `truncation_reason`, `nodes_visited`, `nodes_pending`, and `timeout_ms`. If
  an accessibility provider stops answering, the turn continues without
  state and records `state_capture_timeout`. For an action refused before
  dispatch, such as a click with an unknown or expired `capture_id`, the
  state walk is skipped and the state is recorded as `not_applicable` with
  the classification `action_refused_before_dispatch`. Pass
  `include_accessibility_tree: false` to record without state. On macOS a
  native table, list or outline that reports which rows are in view shows
  only those, even when the action targeted another row. A closing line of
  `tree_markdown` counts the rows left out, and `truncated` stays `false`
  for them.
- `before.png` and `after.png`: target-window images immediately before
  and after the action. Window capture remains scoped to the target when
  another window covers it.
- `evidence.json`: capture status for each phase. Missing expected capture
  has an explicit classification instead of disappearing from the turn.
- `app_state.json` and `screenshot.png`: compatibility aliases for
  `after_state.json` and `after.png`.
- `action.json`: the tool name, full input arguments, result
  summary, result-error flag, pid, click point (when applicable), ISO-8601
  timestamp.
- `click.png`: for a `click` that presses a button, a copy of the pre-input image with a red marker drawn at
  the click point. Usually that source is `before.png`. When Windows scrolls
  an element into view during an action, it retains an additional
  `click_source.png` immediately before coordinate input. In that case,
  `action.json` names `click_point_image: "click_source.png"`, and
  `evidence.json` records `click.source_image` and the `click_source` capture
  status. The original before/after images and state remain intact.
  **Both addressing modes are covered:** explicit
  `x, y` clicks use the platform's recording-coordinate mapping, and
  `element_token`-addressed clicks resolve to the element's center
  via the live AX/UIA cache, then convert to the retained image's coordinate
  space. Native Hyprland recording retains the output image, so both kinds of
  marker use output coordinates. Pixel markers also account for the target
  window's origin and any snapshot resize. Absent for non-click tools.
  It is also absent, and explicitly
  classified as not applicable, when the driver refuses a click before target
  resolution; no input was aimed in that case. A successful plain macOS AX,
  Linux AT-SPI, or Windows UIA element click (Invoke, Toggle, SelectionItem, or
  ExpandCollapse)
  can activate a control without a visible point, such as an offscreen button.
  In that case, `semantic_action_without_point` records why
  there is no marker. The action must carry explicit accessibility transport
  and known delivery metadata; its before/after state, images, and requested
  video remain required. This exception does not apply to pixel clicks,
  Windows SendInput clicks, uncertain delivery, or failed marker rendering.
  Out-of-image points are rejected, never moved to an image edge. Other dispatched clicks whose markers
  cannot be resolved or rendered remain evidence failures.

## What the recording folder contains

`session.json` sits next to the turn folders and describes the whole
recording:

- `schema_version`: `1`.
- `started_at_unix_ms`: the wall-clock time recording started, in Unix
  epoch milliseconds. Stopping the recording does not change it.
- `started_at_monotonic_ms`: the same value, kept for readers of the
  original schema. Despite its name, it is not a monotonic clock reading.
- `video`: whether `recording.mp4` was captured and, after stop, its
  duration and finalization.
- `cursor`: whether `cursor.jsonl` was sampled and how many samples landed.

## Repeating a sequence

Use the recording as evidence. Before repeating any action, read the current
window or desktop state. Process IDs, window IDs, element tokens, browser
references, and coordinates can all change. Use `run_steps` with fresh targets
and verify the result. For a canceled, partial, or unknown action, first
check whether the original action took effect.
