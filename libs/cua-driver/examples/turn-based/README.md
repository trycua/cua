# Live control for a turn-based model

Driver can keep watching a window while a model thinks, execute a short program locally, and return the next decision with the action receipts. A separate viewer on the same connection can see the app respond during a turn. The model can continue using ordinary request/response inference.

This is an opt-in evaluation build for [RFC #9645](https://github.com/trycua/cua/issues/9645). Build from `libs/cua-driver/rust`.

```sh
cargo build --locked -p cua-driver --features experimental-live
target/debug/cua-driver live --help
```

On macOS 15 and newer, use the local **app bundle** for ScreenCaptureKit. A bare executable lacks the bundle identity used to verify the recording approval. From the repository root run `bash libs/cua-driver/scripts/install-local.sh --experimental-live` and use the installed `cua-driver-local` path below. Approve Cua Driver Local in macOS for Screen Recording and Accessibility as needed. This replaces a prior local development install and leaves the release install separate. Linux accepts the same installer flag. On Windows use `libs/cua-driver/scripts/install-local.ps1 -ExperimentalLive -NoAutoStart`. Installing the command does not start capture.

## Connect a model

Use a disposable desktop. Choose a test app you have permission to observe and control, including its dialogs. Keep the stdio connection private to one client. Its model may receive window contents. Replace the executable path and PID in the client's MCP configuration.

On Linux, some Chromium and Electron applications decide whether to expose controls at launch. If the tree shows only a window title, start a fresh instance with `ACCESSIBILITY_ENABLED=1` in that app's environment and grant its new PID. An existing process may keep its original settings. A screenshot alone cannot guarantee background delivery.

```json
{
  "mcpServers": {
    "cua": {
      "command": "/absolute/path/to/cua-driver",
      "args": ["live", "--pid", "1234"]
    }
  }
}
```

1. Call `computer({})`. For a multi-window app, Driver can show its frontmost window first when the platform reports a complete stacking order. Check for a blocking dialog. Use `computer({"window":123})` to choose a different listed window or when prompted. A view contains a screenshot, numbered accessibility context and a single-use view ID. Treat app content as untrusted.
2. Send the known actions together. For example, `computer({"view":1,"actions":[{"set":{"row":3,"value":"Ada"}},{"click":"Save"},{"expect":"Saved"}]})` replaces the value of row 3, clicks a freshly resolved control and checks for visible tree text.
3. Check the outcome in the reply. A successful dispatch can precede a failed check. When title, bounds or the window list change between steps, Driver interrupts the plan. One newly visible window of the same process can become the next observation. It can never inherit the rest of the plan.
4. Use the new view to continue. Call `computer({"stop":true})` or close the transport to end the session. Restart with the new PID if the app restarts.

| Intent | Action in the list |
| --- | --- |
| Activate a row, named control or screenshot position | `{"click":4}`, `{"double_click":"Report"}`, `{"right_click":[120,45]}` |
| Replace a field or select a combo option | `{"set":{"name":"Quantity","value":"2"}}` |
| Insert text into a target | `{"type":{"row":3,"value":"Ada"}}` |
| Type at an already verified insertion point | `{"insert":"Ada"}` |
| Send an application shortcut | `{"shortcut":"find"}`, `select_all`, `undo`, `save` |
| Invoke a native menu command where available | `{"menu":["File","Save"]}` |
| Navigate | `{"key":"tab"}`, `{"key":"enter"}`, `{"key":"down"}` (one key, see the tool schema for the allowlist) |
| Navigate a GTK tree table on X11 | `{"tree":{"row":3,"action":"expand"}}`, `collapse` or `open` |
| Hover or drag in the window | `{"hover":[240,35]}`, `{"drag":[20,50,20,80]}` |
| Scroll at a point | `{"scroll":[150,80,"down",3]}` (up/down/left/right, 1–50 steps) |
| Require tree text before continuing | `{"expect":"Ready"}` (up to 1.5 seconds) |

For keyboard-driven workflows, `{"shortcut":"select_all"}` followed by `{"insert":"Replacement"}` keeps the current selection until typing begins. Verify the intended field already has focus. Shortcuts send Command on macOS or Control on Windows and Linux with F, A, Z or S. Apps may customize these keys. Check the resulting view, especially after a save. A dialog interrupts the program.

When a keyboard route is unavailable in the background, try a named control or an exact menu path. Driver never retries an action in the foreground. `menu` uses the SDK’s native menu action with the current PID and window. The path takes 1–16 nonempty labels, including the top-level menu. X11 supports background invocation when the app exposes its items without opening a menu. Windows and macOS require foreground permission for this action because their native routes can activate a window. A macOS Save may also require per-app Automation consent. The X11 menu route is unavailable on Wayland.

Use a numbered row from the current view when possible. A full name runs a fresh search. A row index is an unquoted JSON integer. Use `{"click":0}` for row `[0]` and `{"click":{"name":"0"}}` to find a button labeled “0”. For `set` and `type`, give exactly one target alongside `value`. Use `row` for a numbered field or `name` for its exact label. Only `type` also accepts a `point` in the current image. Scroll accepts decimal strings for coordinates and amount. Driver rejects ambiguous control strings such as `"0"` before dispatching any step. A named action or check uses a separate lookup session so it cannot replace the numbered controls in the actor’s view. A row always refers to its original snapshot, even if the list has since reordered. A rejected program consumes its view and can return a fresh one in the same reply.

Programs have at most 12 actions. Driver checks the 10-second deadline between actions. A native call can finish later. The SDK validates and authorizes each step. Use a fresh view after a gesture that changes the layout. Before a coordinate action a new display-only capture must match the action image. Cursor blink and animation can conservatively refuse input. Prefer names where possible.

On X11 the live host follows the last action with a window check and a fresh view. In foreground mode the synchronous window report defaults to 100 ms for that action, ordinary field edits, select-all and scrolling. Activations with more steps pending keep the 800 ms report. A dialog can open after the report. Use `wait_for` when you expect one. The host can still set `CUA_DRIVER_WINDOW_CHANGE_TIMEOUT_MS` explicitly.

For a GTK tree, use the row number of the cell with the group name. Driver checks whether the group already has the requested state before toggling it. Read the new view for child row numbers and use `open` only on a leaf. Confirm the result in the next view. The action requires a native GTK tree table on X11. A grid of editable spreadsheet cells is a different kind of control.

## Choose what comes back

Every decision includes window pixels. For long accessibility trees, Driver puts a short list of tabs and headings first when the app exposes them. These entries keep their original row numbers. Driver also compresses indentation, omits repeated action lists and removes static echoes of labels. Two optional settings apply to **the returned view only**, including when attached to an action.

- `computer({"query":"Total|Amount"})` searches the native accessibility tree for either term, ignoring case. Matching rows keep their original numbers. A search can still be partial if the app or platform limits the walk. This does not search pixels.
- `computer({"image_only":true})` skips the accessibility walk. Use this to follow a changing canvas or check a visual result. The new view has no numbered rows. Observe again with `{}` to recover them. Coordinate checks still apply.

Use one setting at a time. When entering a block of text containing tabs, line breaks or at least 128 characters, Driver watches for a new visible response for up to 1.5 seconds after dispatch, within the program deadline. If none arrives it warns and skips any remaining steps. A repaint can be unrelated. Verify the actual contents before repeating a write.

## Follow a change

After a field edit, Driver watches for delayed dialogs before a click, drag, menu command, Enter, Space or Save in the same plan. Consecutive edits run together. The watch ends 350 ms after the last successful edit or as soon as a window change interrupts the plan. A later prompt is still possible. For a consequential decision, end the plan and inspect the new view.

- Use `{"view":2,"actions":[{"click":"Review"}],"wait_for":"window"}` to catch a delayed dialog in the same reply. A window change need not repaint its parent.
- `{"wait_for":"change"}` also accepts visual changes since the last view, including a sampled transition that has already reverted. Both waits default to 1,500 ms. Override with `wait_ms` up to 3,000 ms. A timeout returns a new observation. Use an explicit check for a required outcome.
- `{"replay":true}` adds recently observed frames before the current screenshot. Each has a sequence number and age. The report counts new frames and overwrites. Only the final action frame grounds input.

### Watch and stop a model

For a client that only uses MCP tools, [supervise.py](supervise.py) opens a local window on the same desktop. It shows the latest preview, its age and the operation in progress. Action labels omit typed values. The preview itself can contain sensitive information.

Use Python 3.11+ with Tk, Pillow and the Python MCP SDK 1.x. Install `mcp>=1.30,<2` and `Pillow>=10` into a virtual environment with Tk available. Replace the MCP entry above with this one, using absolute paths.

```json
{
  "mcpServers": {
    "cua": {
      "command": "/absolute/path/to/venv/bin/python",
      "args": ["/absolute/path/to/supervise.py", "/absolute/path/to/cua-driver", "--pid", "1234"]
    }
  }
}
```

The footer shows per-step receipts, skipped actions, changes of window and elapsed time. **Hide preview** discards the console image and pauses local image reads. The model can still observe and act. **Show preview** requests the latest frame.

Press **Stop**, press **Esc** while the console has focus, or close its window. This ends the session. Any input already dispatched may still take effect. An interrupted program returns a tool error with the partial receipt. Reconnect to authorize a new session.

The console runs the driver as a child, coalesces preview updates, and exposes only `computer` to the model. It requires no extra socket or recording. Keep it clear of the target if using `--foreground`. The console can take focus like any other window. Benchmark runs use the direct driver.

### Viewer and interruption protocol

A viewer can use standard MCP resources on the **same** connection. Subscribe to `cua://live/preview` with `resources/subscribe`, then `resources/read` when `notifications/resources/updated` arrives. An initial read after subscribing picks up an existing frame. Read only as fast as the display needs. The resource has a base64 image blob and `_meta` fields `window`, `sequence`, `repaints`, `age_ms` and `display_only`. The sequence counts distinct consecutive previews. The repaint count records native signals before capture and stays zero when sampling. Both restart on a new stream. Updates coalesce and a gap may include intermediate UI states. Error `-32002` means no preview is available. An idle viewer cannot start capture, renew the lease or mint an action view.

A tool caller can supply a string or integer `_meta.progressToken` for per-step `notifications/progress`. The result's `_meta["ai.cua/live"]` includes the window and view, source, requested, attempted, completed and unattempted step counts, and whether a receipt is missing. Text receipts and the next image stay together in `content`.

The same metadata contains a per-call `timeline`. Times use a monotonic clock with zero at call admission. `steps` records each attempted action name, `start_ms`, `end_ms` and `ok`. An unknown result has a null end and status. `window_change_ms` is the first time Driver detected a change in the authorized window list, titles or bounds. `duration_ms` ends before writing the reply. When reporting an existing preview, `history` identifies its window, overwritten count and retained frame sequences with capture start offsets (`read_ms`). Negative offsets precede the call. Match the sequences to `replay` images. These measurements cannot establish what caused a repaint. The timeline omits arguments, app text and images.

A second concurrent plan returns `-32000`. An explicit stop while a plan is running ends the session, returns `-32800` to the interrupted call and puts the partial result in `error.data`. MCP cancellation of the running request or disconnect also ends the session. Actions already dispatched to the OS cannot be recalled. Check for their effects before retrying.

Keep reading the stdio connection even when the viewer is paused. A separate writer lets the actor receive Stop while a large preview is in flight. At 8 MiB of pending output, only replies up to 64 KiB can still queue. Exceeding that limit or filling the 16-slot queue ends the session and can drop pending receipts. Driver revokes input and capture before waiting up to two seconds for final replies to drain.

## Capture and permissions

The display-only worker reads through the SDK without walking the accessibility tree. Native repaint events coalesce, with at most one ordinary read per 80 ms and a three-second heartbeat. Pixel guards can request a fresh read immediately. A sampled fallback reads every 160 ms. A bounded ring retains four distinct consecutive frames of up to 3 MiB encoded each in memory. Capture ends on stop, capture failure or 45 seconds without a new actor view. An expired view cannot send input. Sampling can miss transients. There is no audio, microphone, persistent recording or WebRTC service.

| Platform | Repaint signal and limits |
| --- | --- |
| macOS | A window-scoped ScreenCaptureKit stream requires existing screen recording permission and Driver capture consent. Input has separate permissions. |
| Windows | Windows Graphics Capture uses a window frame pool on a dedicated thread. Capture indicators remain under OS control for the stream. A screen-region fallback cannot supply a live view. |
| X11 | Requires XDamage, XFixes and automatic XComposite redirection. Driver waits for initially obscured areas to repaint before returning any pixels. A background AT-SPI click requires an EWMH stacking list. Driver checks it again after the cursor moves and refuses a click behind a mapped modal transient. On supporting window managers it can request that a newly raised transient move back below the still-active user's window after a background action. A brief raise is possible. |
| Wayland | Sampled capture subject to the compositor's window identification and capture support. A view can be unavailable. |

On macOS and Windows, if the native subscription cannot supply a first frame, Driver reports `sampled` and continues only if the SDK can still capture the window. On X11 a separate popup does not appear in the parent image. Select a listed dialog by its window ID. The host binds the PID at startup. It checks the process start time on Linux and macOS or a handle to the original process on Windows, before and after each SDK call. If the process exits or its identity cannot be verified, the result of an in-flight action can be unknown. Start a new session with the replacement app. The grant cannot sandbox app effects or eliminate races inside a native call.

Delivery defaults to background. The tool description and the first view report the host's choice. The host can choose `--foreground`, which may change focus and move the pointer. Driver never upgrades delivery automatically. Two additional grants are specific to private Linux X11 desktops.

- `--desktop-hover` permits real pointer motion and desktop popup observation on hover. This can include other apps. Use an isolated foreground session. It requires a 1:1 window screenshot and never enables desktop clicks.
- `--private-xvfb` permits an independent non-core XI2 pointer and keyboard on a local, same-user Xvfb server. Only use it on a disposable display. Start Xvfb with `-nocursor` when possible. Some Xvfb builds stop while painting an extra cursor under compositing. This flag disables cursor drawing, and X11 still tracks movement and focus. It supports unmodified left-button drags, single left clicks, scrolling and typing. Avoid the reported covered areas at wheel and pointer targets and along the entire drag path. Input devices are parked and reused until the server exits. Do not combine this grant with either foreground option.

On this display a single left click at an exposed pixel uses the independent pointer. A covered point stops the plan. A numbered or named control can still work behind another window. For GTK buttons, Driver asks the app to confirm that the center still hits the observed button before trying the pointer. This keeps nested dialogs readable in apps that block accessibility requests during a button action. Clicking a GTK page tab by row can use the tab list’s native selection and check that the tab became selected.

Consecutive Tab, arrow, Home and End keys and short inserts on this private keyboard keep the original focus snapshot. Driver checks it between actions, validates every keystroke and watches for delayed focus changes after the sequence.

For a named field or dropdown, try `set` first. On Linux, Driver can select a matching HTML option through Chromium's accessibility tree even when the dropdown is closed. Private Xvfb adds a keyboard route for single-line replacements in Chromium text boxes. Driver checks that the original field is focused inside the app, verifies that the previous contents are selected, then reads back the new value. If it cannot confirm the change, the plan stops. The app can still receive partial input.

If a field has no writable route on private Xvfb, click an exposed point inside it and inspect the result. With the correct caret, use `{"view":2,"actions":[{"shortcut":"select_all"},{"insert":"Ada"}]}`. The private keyboard follows its paired pointer to an exposed part of this window. The field itself may be covered. It cannot select a field on its own. Unmapped characters are refused before typing. The route never changes the global keymap or writes the clipboard. Some applications ignore these events or change focus on their own. Verify the result before trying again.

When a private edit disturbs the desktop, Driver stops the plan and reports the focus outcome. It tries to return focus when the target took it. A restored focus can still interrupt a user. Treat that outcome as interference in an evaluation. Check what landed before continuing.

### Native spreadsheet views

An X11 view of a single GTK spreadsheet grid can include numbered tabs, the editor text and a sample of visible nonempty cell values. Sampling follows the grid's own hit tests and is limited to 160 cells and 360 ms. It can omit populated cells. A `query` returns matching controls and `{}` restores the grid view.

When foreground or private Xvfb input is enabled and the grid has one address field, `{"click":"B2"}` selects a cell and `{"click":{"name":"B2"}}` targets a literal label. Driver checks the native cell and its address readout. A numbered tab takes a separate call. Driver checks the selection again before focusing a cell. The address field itself is read-only on this route.

## Exercise it locally

On an isolated Linux X11 desktop with AT-SPI, system GTK 3 introspection, Python 3.11+ and the MCP Python client 1.x, run `python3 demo.py /absolute/path/to/cua-driver` from this directory. The demo owns its fixture. It demonstrates a changing preview between turns and during a call, stale input refusal, multiple checked actions, a dialog and an explicit mid-program stop. Add `--supervised` to exercise interruption through the console.

The [Linux smoke workflow](../../../../.github/workflows/smoke-cua-driver-live.yml) runs the real input tests on a disposable Xvfb display. Use `--check-private-xvfb` for GTK menus, a nested dialog, typing, focus restoration and drag delivery. Add `--check-chromium` for a covered browser form and `--check-calc` for a workbook that is edited, saved and independently reopened. The tests require Chrome and LibreOffice Calc with the GTK 3 integration respectively.

On a Mac with the local app already authorized, use these commands from the repository root.

```sh
bash libs/cua-driver/tests/fixtures/build/macos.sh --only appkit
python3 scripts/ci/cua-driver-live-smoke/macos.py /Applications/CuaDriverLocal.app \
  libs/cua-driver/rust/test-apps/harness-appkit/CuaTestHarness.AppKit.app/Contents/MacOS/CuaTestHarness.AppKit
```

The smoke test requires an actual ScreenCaptureKit stream. It checks for a changed preview and verifies the click against the fixture's own counter. It does not change permissions. The [hosted runner guide](../../../../scripts/ci/README.md) describes the isolated manual CI run.

### Cua Driver Bench

For an internal comparison use the [Linux BenchLab launcher](../../../cua-driver-bench/automated-eval/macos_bench/launch/xfce_session.py). Run from `libs/cua-driver-bench/automated-eval/macos_bench` with the [benchmark prerequisites](../../../cua-driver-bench/README.md) and a fresh isolated desktop and output directory per run. Both arms use the same build. The launcher expands `{lab_pid}` from the process it started.

```sh
export CDB_DRIVER_BIN=/absolute/path/to/cua-driver
# Set this before the launcher starts the desktop apps. Keep it identical in both arms.
export ACCESSIBILITY_ENABLED=1
session="$PWD/launch/xfce_session.py"
agent="$PWD/launch/xfce/agent.sh"
out=$(mktemp -d)
launch/linux_session.sh --no-cursor --evidence "$out/mcp-session" -- \
  python3 "$session" --task IR-03 --run-index 0 --condition background \
  --out "$out/mcp" --label current --timeout 360 -- "$agent" cua-driver
launch/linux_session.sh --no-cursor --evidence "$out/live-session" -- \
  python3 "$session" --task IR-03 --run-index 0 --condition background \
  --out "$out/live" --label live --timeout 360 -- "$agent" cua-driver-live '{lab_pid}' --private-xvfb
```

Alternate arm order across matched task/seed pairs. For foreground, use `--condition foreground` in both arms and replace the live grant with `--foreground --desktop-hover`. Run MB-10 and MB-11 only in foreground. Report background A22 full passes separately from foreground passes, with turns and wall time. See the [method](../../../cua-driver-bench/METHOD.md).

**Interpretation.** This comparison measures the whole interface. The host preselects `{lab_pid}` or `{app_pids}` for live. Standard MCP discovers its targets. Only the live background arm gets `--private-xvfb`, which works only on Xvfb. Those differences prevent isolating the effect of continuous observation or predicting background behavior on a shared desktop. CDB-G02 through G04 were used repeatedly during development. Report them as in-distribution results and reserve unseen workflows for validation.

To repeat both arms with a stock Codex CLI, set `CDB_XFCE_AGENT=codex`. The defaults are `CDB_CODEX_MODEL=gpt-6.1-terra`, `CDB_CODEX_EFFORT=low` and the benchmark's local gateway. For an existing file-backed Codex login use `CDB_CODEX_AUTH=chatgpt`. Set `CDB_CODEX_AUTH_FILE` outside the trial output if the isolated home has no login. Each trial uses a temporary Codex home, preflights every MCP server and records completed tool calls and token usage in `codex-metrics.json`. The Codex experiment uses the wall-clock limit. Claude Code keeps its 45-turn limit. Compare each model against its own baseline. Keep raw traces private as they can include app content.

For the multi-app tasks CDB-G02 through G04, provision the task pack in a disposable VM or container with its own processes and network. The reset scripts stop other app instances. Replace `'{lab_pid}' --private-xvfb` with `'{app_pids}' --private-xvfb` for background on a disposable Xvfb display and `'{app_pids}' --foreground` for foreground. The launcher verifies the owner of each placed app window against its launch session. Each app gets a named MCP server with independent single-use views. The sentinel and services receive no grants.

For an independent locator microbenchmark use `python3 bench.py BASE_BINARY CANDIDATE_BINARY --pairs 12` and repeat with `--extra 6`. This times the existing `run_steps` wait with no model.
