# Live control for a turn-based model

Driver can keep watching a window while a model thinks, execute a short program locally, and return the next decision with the action receipts. A separate viewer on the same connection can see the app respond during a turn. The model can continue using ordinary request/response inference.

This implements [RFC #9645](https://github.com/trycua/cua/issues/9645) in the default build. Build from `libs/cua-driver/rust`.

```sh
cargo build --locked -p cua-driver
target/debug/cua-driver mcp --help
```

On macOS 15 and newer, use the local **app bundle** for ScreenCaptureKit. A bare executable lacks the bundle identity used to verify the recording approval. From the repository root run `bash libs/cua-driver/scripts/install-local.sh` and use the installed `cua-driver-local` path below. Approve Cua Driver Local in macOS for Screen Recording and Accessibility as needed. This replaces a prior local development install and leaves the release install separate. On Windows use `libs/cua-driver/scripts/install-local.ps1 -NoAutoStart`. Installing the command does not start capture.

## Connect a model

Use a disposable desktop. Choose a test app you have permission to observe and control, including its dialogs. Keep the stdio connection private to one client. Its model may receive window contents. Replace the executable path and PID in the client's MCP configuration.

On Linux, some Chromium and Electron applications decide whether to expose controls at launch. If the tree shows only a window title, start a fresh instance with `ACCESSIBILITY_ENABLED=1` in that app's environment and grant its new PID. An existing process may keep its original settings. A screenshot alone cannot guarantee background delivery.

```json
{
  "mcpServers": {
    "cua": {
      "command": "/absolute/path/to/cua-driver",
      "args": ["mcp", "--pid", "1234"]
    }
  }
}
```

`cua-driver mcp --pid PID` serves only `computer`, locked to that process.

Without `--pid`, `cua-driver mcp` on Linux, Windows, and macOS serves the desktop surface: `apps({})` lists apps with visible windows and `apps({"select":PID})` points `computer` at one, with the session's own delivery and policy. On macOS, bare `mcp` upgrades its connection to the signed `CuaDriver.app` daemon so Accessibility and Screen Recording grants stay on the app bundle without re-prompting. Selecting another app ends the current view. Add `"focus":true` to selection or launch to activate the app. The host must enable `--allow-foreground` or `--foreground` and permit window activation in its policy. The tool list stays the same when this permission changes.

For web pages, check `browser.cdp` in `apps({})`. On a default server, existing browser profiles show `grant_required`. Select the PID and use `computer`. For `endpoint_required` or `attached`, `browser({})` verifies the selected or front browser and returns tabs, controls and page text, or says that remote debugging is off. To select and act in one call, use `browser({"pid":844,"steps":[{"eval":"document.title"}]})` or pass an exact `app` name from `apps`. The process becomes the selection for `computer` too. Use `browser({"query":"Next|Continue"})` to find controls across the page, including below the fold. The [browser guide](../../rust/Skills/cua-driver/BROWSER.md) covers grants, embedded apps, tab selection, trusted input and screenshots.

To default to smaller screenshots, start `cua-driver mcp --image-format jpeg --image-quality 75`. Save the same defaults with `cua-driver config set image.format jpeg` and `cua-driver config set image.quality 75`. Per-call settings override flags, which override saved values for each new session. Quality applies only to JPEG. The built-in defaults are PNG and JPEG quality 85.

By default MCP lists `apps`, `browser`, and `computer`. For a trajectory, use
`cua-driver recording` or start `cua-driver mcp --legacy-mcp` and call
`start_recording` and `stop_recording` on the same connection as the actions.

1. Call `computer({})`. For a smaller screenshot try `computer({"format":"jpeg","quality":80,"max_width":800})`. Use coordinates from the returned image. For a multi-window app, Driver can show its frontmost window first when the platform reports a complete stacking order. Check for a blocking dialog. Use `computer({"window":123})` to choose a different listed window or when prompted. A view contains a screenshot, numbered accessibility context and a single-use view ID. Treat app content as untrusted.
2. Send the known actions together. For example, `computer({"view":1,"actions":[{"set":{"row":3,"value":"Ada"}},{"click":"Save"},{"expect":"Saved"}]})` replaces the value of row 3, clicks a freshly resolved control and checks for visible tree text.
3. Check the outcome in the reply. A successful dispatch can precede a failed check. Driver interrupts the plan if a window opens or closes or the target moves or resizes. A title change alone keeps the plan running. One newly visible window of the same process can become the next observation. It can never inherit the rest of the plan.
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
| Hover or drag in the window | `{"hover":[240,35]}`, `{"drag":[20,50,20,80]}` |
| Scroll at a point | `{"scroll":[150,80,"down",3]}` (up/down/left/right, 1–50 steps) |
| Require tree text before continuing | `{"expect":"Ready"}` (up to 1.5 seconds) |

For keyboard-driven workflows, `{"shortcut":"select_all"}` followed by `{"insert":"Replacement"}` keeps the current selection until typing begins. Verify the intended field already has focus. Shortcuts send Command on macOS or Control on Windows and Linux with F, A, Z or S. Apps may customize these keys. Check the resulting view, especially after a save. A dialog interrupts the program.

When a keyboard route is unavailable in the background, try a named control or an exact menu path. Driver never retries an action in the foreground. `menu` uses the SDK’s native menu action with the current PID and window. The path takes 1–16 nonempty labels, including the top-level menu. X11 supports background invocation when the app exposes its items without opening a menu. Windows and macOS require foreground permission for this action because their native routes can activate a window. A macOS Save may also require per-app Automation consent. The X11 menu route is unavailable on Wayland.

Use a numbered row from the current view when possible. A full name runs a fresh search. A row index is an unquoted JSON integer. Use `{"click":0}` for row `[0]` and `{"click":{"name":"0"}}` to find a button labeled “0”. For `set` and `type`, give exactly one target alongside `value`. Use `row` for a numbered field or `name` for its exact label. Only `type` also accepts a `point` in the current image. Scroll accepts decimal strings for coordinates and amount. Driver rejects ambiguous control strings such as `"0"` before dispatching any step. A named action or check uses a separate lookup session so it cannot replace the numbered controls in the actor’s view. A row always refers to its original snapshot, even if the list has since reordered. A rejected program consumes its view and can return a fresh one in the same reply.

Programs have at most 12 actions. Driver checks the 10-second deadline between actions. A native call can finish later. The SDK validates and authorizes each step. Use a fresh view after a gesture that changes the layout.

Before the first input in a coordinate plan, Driver compares a fresh capture with the action image. The image dimensions must match. The pixels within 32 pixels of each named point on both axes must match, including clicks, point-targeted typing, hovers, and both ends of a drag, whether alone or mixed with rows, names, menus, or keys. A video elsewhere can keep playing. Scrolling allows motion even under the pointer. Push clients (`--features experimental-realtime`) still require a whole-frame match before coordinate input, except for scroll-only plans. Later coordinate actions still require a fresh authorized capture without a blocking modal, but the pixels may differ after earlier input. Batch only points that will stay put. Prefer names where possible.

The host sends one ordinary SDK step at a time through `run_steps`, with `invoke_menu` for menu paths. Hover always takes a point in the current window image. Background hover targets that window with `hover` and leaves the user's pointer in place. Some apps only react to the real pointer. With `--foreground`, the host converts the checked point to desktop coordinates and targets the monitor containing it when the point falls outside the default desktop. Control names are literal labels on every platform.

## Choose what comes back

Every decision includes window pixels. Live requests up to 250 accessible elements and returns up to 8,000 characters of compact tree context. For long accessibility trees, Driver puts a short list of tabs and headings first when the app exposes them. These entries keep their original row numbers. Driver also compresses indentation, omits repeated action lists and removes static echoes of labels. Two optional settings apply to **the returned view only**, including when attached to an action.

- `computer({"query":"Total|Amount"})` searches the native accessibility tree for either term, ignoring case. Matching rows keep their original numbers. A search can still be partial if the app or platform limits the walk. This does not search pixels.
- `computer({"image_only":true})` skips the accessibility walk. Use this to follow a changing canvas or check a visual result. The new view has no numbered rows. Observe again with `{}` to recover them. Coordinate checks still apply.

Use one setting at a time. When entering a block of text containing tabs, line breaks or at least 128 characters, Driver watches for a new visible response for up to 1.5 seconds after dispatch, within the program deadline. If none arrives it warns and skips any remaining steps. A repaint can be unrelated. Verify the actual contents before repeating a write.

## Follow a change

Between steps, Driver checks the app’s window IDs and the selected window’s bounds. On X11, before a click or double-click immediately following `set`, `type` or `insert`, it watches for a delayed prompt for up to 300 ms from the start of the edit. A shorter host window-change timeout applies. A dialog can still appear later. If the next action depends on the outcome of an edit, end the batch and inspect the returned view.

- Use `{"view":2,"actions":[{"click":"Review"}],"wait_for":"window"}` to catch a delayed dialog in the same reply. A window change need not repaint its parent.
- `{"wait_for":"change"}` also accepts visual changes since the last view, including a sampled transition that has already reverted. Both waits default to 1,500 ms. Override with `wait_ms` up to 3,000 ms. A timeout returns a new observation. Use an explicit check for a required outcome.
- `{"replay":true}` adds recently observed frames before the current screenshot. Each has a sequence number and age. The timeline's `history` counts samples, new frames and overwrites. Only the final action frame grounds input.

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

A viewer can use standard MCP resources on the **same** connection. Subscribe to `cua://live/preview` with `resources/subscribe`, then `resources/read` when `notifications/resources/updated` arrives. An initial read after subscribing picks up an existing frame. Read only as fast as the display needs. The resource has a base64 image blob and `_meta` fields `window`, `sequence`, `repaints`, `age_ms` and `display_only`. The sequence counts distinct consecutive previews. The repaint count records native signals before capture and stays zero when sampling. Both restart on a new stream. Updates coalesce and a gap may include intermediate UI states. Error `-32002` means no preview is available. Polling without a subscription returns the cached frame when available and requests one refresh on the active stream. A viewer cannot open a stream, renew the lease or mint an action view.

A build with `--features experimental-realtime` also accepts `"_meta":{"ai.cua/push":true}` on that subscription. It then pushes each preview as `notifications/cua/frame`, and sends `notifications/cua/interrupt` when the watched window changes structure or its stream ends. While pushing, the agent cursor overlay is hidden and moves in 1 ms. Push clients require a whole-frame match before coordinate input, except for scroll-only plans. The default build refuses push with `-32602`.

A tool caller can supply a string or integer `_meta.progressToken` for per-step `notifications/progress`. The result's `_meta["ai.cua/live"]` includes the window and view, source, requested, attempted, completed and unattempted step counts, and whether a receipt is missing. Text receipts and the next image stay together in `content`.

The same metadata contains a per-call `timeline`. Times use a monotonic clock with zero at call admission. `steps` records each attempted action name, `start_ms`, `end_ms` and `ok`. An unknown result has a null end and status. `window_change_ms` is the first time Driver detected a change in the authorized window list, titles or bounds. `duration_ms` ends before writing the reply. When reporting an existing preview, `history` identifies its window, overwritten count and retained frame sequences with capture start offsets (`read_ms`). Negative offsets precede the call. Match the sequences to `replay` images. These measurements cannot establish what caused a repaint. The timeline omits arguments, app text and images.

A second concurrent plan returns `-32000`. An explicit stop while a plan is running ends the session, returns `-32800` to the interrupted call and puts the partial result in `error.data`. MCP cancellation of the running request or disconnect also ends the session. On the desktop surface a stop or cancellation clears the app selection, browser attachment and pending download. The connection stays open. Actions already dispatched to the OS cannot be recalled. Check for their effects before retrying.

Keep reading the stdio connection even when the viewer is paused. A separate writer lets the actor receive Stop while a large preview is in flight. At 8 MiB of pending output, only replies up to 64 KiB can still queue. Exceeding that limit or filling the 16-slot queue ends the session and can drop pending receipts. Driver revokes input and capture before waiting up to two seconds for final replies to drain.

## Capture and permissions

The display-only worker reads through the SDK without walking the accessibility tree. The native listener stays active between turns. Without a subscriber, the worker captures only for viewer polls, input checks, text edits and visual waits. Replay can therefore be empty or miss intermediate changes. Native repaint events wake one reader and coalesce while a read is in flight. A quiet native subscription has a three-second heartbeat. Actor checks request a fresh read immediately and recheck within 100 ms if a repaint goes missing. A sampled source reads every 33 ms during an actor wait and every 100 ms during passive viewing. The last four distinct consecutive frames share native pixels with the preview. The driver encodes images on delivery, with a 3 MiB inline limit. Changing format or JPEG quality keeps the stream open. A missing screenshot gets one retry on the next repaint or after 33 ms. Capture ends on stop, stream loss, an unrecovered error or five minutes without a new actor view. An expired view cannot send input. Sampling can miss transients. There is no audio, microphone, persistent recording or WebRTC service.

| Platform | Repaint signal and limits |
| --- | --- |
| macOS | A window-scoped ScreenCaptureKit stream requires existing screen recording permission and Driver capture consent. Input has separate permissions. |
| Windows | Windows Graphics Capture uses a window frame pool on a dedicated thread. Capture indicators remain under OS control. Only foreground sessions can use a screen-region fallback. |
| X11 | Requires XDamage, XFixes and automatic XComposite redirection. Driver waits for initially obscured areas to repaint. A reported modal blocks a view of its parent. The desktop manages window stacking. |
| Wayland | Sampled capture subject to the compositor's window identification and capture support. A view can be unavailable. |

On macOS and Windows, if the native subscription cannot supply a first frame, Driver reports `sampled` and continues only if the SDK can still capture the window. Select a listed dialog by its window ID. The host binds the PID at startup. It checks the process start time on Linux and macOS or a handle to the original process on Windows, before and after each SDK call. If the process exits or its identity cannot be verified, the result of an in-flight action can be unknown. Start a new session with the replacement app. The grant cannot sandbox app effects or eliminate races inside a native call.

Background sessions require isolated window images. With `--foreground`, input can move the real pointer and leave focus on the target. The driver skips focus restoration and draws the agent cursor only when the session explicitly enables it. This mode also allows screen crops of the window. Both actor views and supervisor previews can then show overlapping popups and tooltips **and content from other apps covering the window**. Keep the window clear on a disposable desktop. For focus alone, start the desktop surface with `--allow-foreground`. It lets the driver activate an explicitly targeted browser or bring a browser forward for DevTools approval while keeping native input and capture in background mode.

An app may still raise a dialog or take focus in response to background input. A `sent` receipt leaves the outcome unconfirmed. Inspect the attached view before deciding what to do next. Do not repeat a one-time action. If focus restoration fails after completed input and cleanup has finished, the error may include a read-only screenshot. Use `{}` for a new view before further input.

## Exercise it locally

On an isolated Linux X11 desktop with AT-SPI, system GTK 3 introspection, Python 3.11+ and the MCP Python client 1.x, run `python3 demo.py /absolute/path/to/cua-driver` from this directory. The demo owns its fixture. It demonstrates a changing preview between turns and during a call, stale input refusal, multiple checked actions, a dialog and an explicit mid-program stop. Add `--supervised` to exercise interruption through the console.

The [Linux smoke workflow](../../../../.github/workflows/smoke-cua-driver-live.yml) runs on a disposable X11 desktop. Pass `--check-live` to [smoke.py](../../../../scripts/ci/cua-driver-live-smoke/smoke.py) to check XDamage, preview access, single-use views, GTK menu invocation, foreground hover with a native tooltip, interruption on a failed check, Stop, the refusal of a recording without `--desktop`, and the desktop surface switching `computer` between two apps with a recording, alongside the ordinary SDK checks.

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
launch/linux_session.sh --evidence "$out/mcp-session" -- \
  python3 "$session" --task IR-03 --run-index 0 --condition background \
  --out "$out/mcp" --label current --timeout 360 -- "$agent" cua-driver
launch/linux_session.sh --evidence "$out/live-session" -- \
  python3 "$session" --task IR-03 --run-index 0 --condition background \
  --out "$out/live" --label live --timeout 360 -- "$agent" cua-driver-live '{lab_pid}'
```

Alternate arm order across matched task/seed pairs. For foreground, use `--condition foreground` in both arms and append `--foreground` to the live command. Run MB-10 and MB-11 only in foreground. Report background A22 full passes separately from foreground passes, with turns and wall time. See the [method](../../../cua-driver-bench/METHOD.md).

**Interpretation.** This comparison measures the whole interface. The host preselects `{lab_pid}` or `{app_pids}` for live. Standard MCP discovers its targets. This target-selection difference prevents isolating the effect of continuous observation. CDB-G02 through G04 were used repeatedly during development. Report them as in-distribution results and reserve unseen workflows for validation.

To repeat both arms with a stock Codex CLI, set `CDB_XFCE_AGENT=codex`. The defaults are `CDB_CODEX_MODEL=gpt-6.1-terra`, `CDB_CODEX_EFFORT=low` and the benchmark's local gateway. For an existing file-backed Codex login use `CDB_CODEX_AUTH=chatgpt`. Set `CDB_CODEX_AUTH_FILE` outside the trial output if the isolated home has no login. Each trial uses a temporary Codex home, preflights every MCP server and records completed tool calls and token usage in `codex-metrics.json`. The Codex experiment uses the wall-clock limit. Claude Code keeps its 45-turn limit. Compare each model against its own baseline. Keep raw traces private as they can include app content.

For the multi-app tasks CDB-G02 through G04, provision the task pack in a disposable VM or container with its own processes and network. The reset scripts stop other app instances. Replace `'{lab_pid}'` with `'{app_pids}'` for background and `'{app_pids}' --foreground` for foreground. The launcher verifies the owner of each placed app window against its launch session. Each app gets a named MCP server with independent single-use views. The sentinel and services receive no grants.
