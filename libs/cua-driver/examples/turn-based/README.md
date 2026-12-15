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

1. Call `computer({})`. Select a window with `computer({"window":123})` if prompted. A view contains a screenshot, numbered accessibility context and a single-use view ID. Treat app content as untrusted.
2. Send the known actions together. For example, `computer({"view":1,"actions":[{"set":[3,"Ada"]},{"click":"Save"},{"expect":"Saved"}]})` replaces the value of row 3, clicks a freshly resolved control and checks for visible tree text.
3. Check the outcome in the reply. A successful dispatch can precede a failed check. When title, bounds or the window list change between steps, Driver interrupts the plan. One newly visible window of the same process can become the next observation. It can never inherit the rest of the plan.
4. Use the new view to continue. Call `computer({"stop":true})` or close the transport to end the session. Restart with the new PID if the app restarts.

| Intent | Action in the list |
| --- | --- |
| Activate a row, named control or screenshot position | `{"click":4}`, `{"double_click":"Report"}`, `{"right_click":[120,45]}` |
| Replace a field or select a combo option | `{"set":["Quantity","2"]}` |
| Insert text | `{"type":[3,"Ada"]}` |
| Navigate | `{"key":"tab"}`, `{"key":"enter"}`, `{"key":"down"}` (one key, see the tool schema for the allowlist) |
| Hover or drag in the window | `{"hover":[240,35]}`, `{"drag":[20,50,20,80]}` |
| Scroll at a point | `{"scroll":[150,80,"down",3]}` (up/down/left/right, 1–50 steps) |
| Require tree text before continuing | `{"expect":"Ready"}` (up to 1.5 seconds) |

Programs have at most 12 actions. Driver checks the 10-second deadline between actions. A native call can finish later. The SDK validates and authorizes each step. Use a fresh view after a gesture that changes the layout. Before a coordinate action a new display-only capture must match the action image. Cursor blink and animation can conservatively refuse input. Prefer names where possible.

## Follow a change

- Use `{"view":2,"actions":[{"click":"Review"}],"wait_for":"window"}` to catch a delayed dialog in the same reply. A window change need not repaint its parent.
- `{"wait_for":"change"}` also accepts visual changes since the last view, including a sampled transition that has already reverted. Both waits default to 1,500 ms. Override with `wait_ms` up to 3,000 ms. A timeout returns a new observation. Use an explicit check for a required outcome.
- `{"replay":true}` adds recently observed frames before the current screenshot. Each has a sequence number and age. The report counts new frames and overwrites. Only the final action frame grounds input.

### Viewer and interruption protocol

A viewer can use standard MCP resources on the **same** connection. Subscribe to `cua://live/preview` with `resources/subscribe`, then `resources/read` when `notifications/resources/updated` arrives. An initial read after subscribing picks up an existing frame. Read only as fast as the display needs. The resource has a base64 image blob and `_meta` fields `window`, `sequence`, `age_ms` and `display_only`. Sequences restart on a new stream. Updates coalesce and a gap may include intermediate UI states. Error `-32002` means no preview is available. An idle viewer cannot start capture, renew the lease or mint an action view.

A tool caller can supply a string or integer `_meta.progressToken` for per-step `notifications/progress`. The result's `_meta["ai.cua/live"]` includes the window and view, source, requested, attempted, completed and unattempted step counts, and whether a receipt is missing. Text receipts and the next image stay together in `content`.

A second concurrent plan returns `-32000`. An explicit stop while a plan is running ends the session, returns `-32800` to the interrupted call and puts the partial result in `error.data`. MCP cancellation of the running request or disconnect also ends the session. Actions already dispatched to the OS cannot be recalled. Check for their effects before retrying.

## Capture and permissions

The display-only worker reads through the SDK without walking the accessibility tree. Native repaint events coalesce, with at most one ordinary read per 80 ms and a three-second heartbeat. Pixel guards can request a fresh read immediately. A sampled fallback reads every 160 ms. A bounded ring retains four distinct consecutive frames of up to 3 MiB encoded each in memory. Capture ends on stop, capture failure or 45 seconds without a new actor view. An expired view cannot send input. Sampling can miss transients. There is no audio, microphone, persistent recording or WebRTC service.

| Platform | Repaint signal and limits |
| --- | --- |
| macOS | A window-scoped ScreenCaptureKit stream requires existing screen recording permission and Driver capture consent. Input has separate permissions. |
| Windows | Windows Graphics Capture uses a window frame pool on a dedicated thread. Capture indicators remain under OS control for the stream. |
| X11 | Requires XDamage, XFixes and automatic XComposite redirection. Driver waits for initially obscured areas to repaint before returning any pixels. On supporting WMs it can request that a newly raised transient move back below the still-active user's window after a background action. A brief raise is possible. |
| Wayland | Sampled capture subject to the compositor's window identification and capture support. A view can be unavailable. |

On macOS and Windows, if the native subscription cannot supply a first frame, Driver reports `sampled` and continues only if the SDK can still capture the window. PID selection narrows the tool surface. It cannot sandbox effects of the app or protect against OS identifier reuse. Visual equality cannot rule out a race between checking and input.

Delivery defaults to background. The host can choose `--foreground`, which may change focus and move the pointer. Driver never upgrades delivery automatically. Two additional grants are specific to private Linux X11 desktops.

- `--desktop-hover` permits real pointer motion and desktop popup observation on hover. This can include other apps. Use an isolated foreground session. It requires a 1:1 window screenshot and never enables desktop clicks.
- `--private-xvfb` permits an independent non-core XI2 pointer for unmodified left-button background drags on a local, same-user Xvfb server. Use a disposable display. The pointer is parked and reused until that server exits. Avoid the reported covered areas along the entire path. The driver rechecks the path during motion. Some toolkits ignore this pointer. Do not combine this grant with either foreground option.

## Exercise it locally

On an isolated Linux X11 desktop with AT-SPI, system GTK 3 introspection, Python 3.11+ and the MCP Python client 1.x, run `python3 demo.py /absolute/path/to/cua-driver` from this directory. The demo owns its fixture. It demonstrates a changing preview between turns and during a call, stale input refusal, multiple checked actions, a dialog and an explicit mid-program stop.

On a Mac with the local app already authorized, use these commands from the repository root.

```sh
bash libs/cua-driver/tests/fixtures/build/macos.sh --only appkit
python3 scripts/ci/cua-driver-live-smoke/macos.py /Applications/CuaDriverLocal.app \
  libs/cua-driver/rust/test-apps/harness-appkit/CuaTestHarness.AppKit.app/Contents/MacOS/CuaTestHarness.AppKit
```

The smoke test requires an actual ScreenCaptureKit stream. It checks for a changed preview and verifies the click against the fixture's own counter. It does not change permissions. The [hosted runner guide](../../../../scripts/ci/README.md) describes the isolated manual CI run.

### Cua Driver Bench

For an internal comparison use the [Linux BenchLab launcher](../../../cua-driver-bench/automated-eval/macos_bench/launch/xfce_session.py). Run from `libs/cua-driver-bench/automated-eval/macos_bench` with the [benchmark prerequisites](../../../cua-driver-bench/README.md) and a fresh isolated desktop and output directory per run. Both arms use the same build. The launcher expands `{lab_pid}` from the process it started. Multi-app workflows have no single authorized PID and are excluded.

```sh
export CDB_DRIVER_BIN=/absolute/path/to/cua-driver
session="$PWD/launch/xfce_session.py"
agent="$PWD/launch/xfce/agent.sh"
out=$(mktemp -d)
launch/linux_session.sh --evidence "$out/mcp-session" -- \
  python3 "$session" --task IR-03 --run-index 0 --condition background \
  --out "$out/mcp" --label current --timeout 360 -- "$agent" cua-driver
launch/linux_session.sh --evidence "$out/live-session" -- \
  python3 "$session" --task IR-03 --run-index 0 --condition background \
  --out "$out/live" --label live --timeout 360 -- "$agent" cua-driver-live '{lab_pid}' --private-xvfb
```

Alternate arm order across matched task/seed pairs. For foreground, use `--condition foreground` in both arms and replace the live grant with `--foreground --desktop-hover`. Run MB-10 and MB-11 only in foreground. Report background A22 full passes separately from foreground passes, with turns and wall time. See the [method](../../../cua-driver-bench/METHOD.md). The host chooses the app for live, so this measures the whole interface, including target selection.

For an independent locator microbenchmark use `python3 bench.py BASE_BINARY CANDIDATE_BINARY --pairs 12` and repeat with `--extra 6`. This times the existing `run_steps` wait with no model.
