# Embedding cua-driver in your application without introducing new permissions

This guide is for teams shipping a macOS app (an "agent harness") that wants
cua-driver's background computer-use and agent-cursor overlay **inside their
own app**, without shipping a second app bundle and without their users ever
seeing a second macOS permission prompt. Your app requests Accessibility and
Screen Recording once; the embedded driver inherits those grants.

A working daemon-host reference lives in the cua repo at
`libs/cua-driver/rust/examples/embedded-host-macos/`
(https://github.com/trycua/cua). This doc ships standalone in the skill
pack, so the path is given rather than a relative link.

## How macOS attributes these permissions (what you must know)

macOS TCC (the privacy system behind System Settings → Privacy & Security)
does not attribute Accessibility or Screen Recording to an executable path.
It attributes them to the **responsible process**: the app at the top of the
process's launch chain, as tracked by the kernel/LaunchServices. When your
signed app spawns a child with `posix_spawn`, `NSTask`/`Process`, or plain
`fork`/`exec`, that child stays inside _your_ responsibility chain: TCC
checks made by the child are answered with **your app's** grants, and any
prompt it triggered would name **your app**. This is exactly the behavior
embedding relies on: grant once to the host, and every well-behaved child
inherits. (Apple documents the attribution chain; you can watch it live with
`log stream --debug --predicate 'subsystem == "com.apple.TCC" AND eventMessage BEGINSWITH "AttributionChain"'`.)

Two things break the chain, and both are things the embedded driver must
_not_ do (and, in embedded mode, does not do). First, launching via
LaunchServices (`open -a …`, `NSWorkspace.open`) makes the launched app its
own responsible process. Second, a process can explicitly _disclaim_
responsibility for a child (`responsibility_spawnattrs_setdisclaim`), making
the child its own responsible process: standalone cua-driver does this on
purpose so its permissions attach to a stable `com.trycua.driver` identity
instead of whatever terminal launched it. Embedded mode turns that off.

Note this is TCC **responsibility** inheritance: it is unrelated to App
Sandbox inheritance (`com.apple.security.inherit`). This guide assumes a
non-sandboxed host, which is typical for agent harnesses; a sandboxed host
spawning a non-sandboxed helper raises separate App Sandbox questions that
embedded mode does not address.

## Preferred application SDK: same-process runtime

Python and TypeScript applications should normally import the packaged SDK and
create `CuaDriver` directly. This path does not start an executable or open a
socket, and TCC checks execute as the importing application:

```ts
import { CuaDriver } from '@trycua/cua-driver';

const driver = CuaDriver.create(undefined);
try {
  const metadata = await driver.metadata();
  // Invoke typed driver operations here.
} finally {
  await driver.shutdown();
  driver.uniffiDestroy();
}
```

The direct runtime never presents macOS permission UI. Even
`check_permissions({prompt: true})` is forced into a read-only check and
reports the host as the responsible permission owner. After the host changes
Accessibility or Screen Recording grants, fully relaunch the host before
creating a replacement runtime.

The AppKit agent-cursor overlay is not available in an arbitrary direct
runtime. Until a host installs a certified main-thread UI adapter, overlay
methods return structured `facility_unavailable` results. Use the private
worker or daemon-backed host when the visible overlay is required.

Use the daemon-backed host below only when the application must also provide a
stable MCP endpoint to an external agent, coordinate external clients, or keep
the automation runtime isolated from the application process.

## Launching the daemon-backed host

```sh
# env var form: set by the host on the child process
CUA_DRIVER_EMBEDDED=1 CUA_DRIVER_HOST_BUNDLE_ID=com.yourco.yourapp \
  cua-driver serve --socket /tmp/yourapp-cua.sock

# after the daemon socket is ready, start the stdio MCP proxy
CUA_DRIVER_EMBEDDED=1 cua-driver mcp --socket /tmp/yourapp-cua.sock
```

Requirements on the host side:

- **Spawn `cua-driver serve --embedded` directly** as a child process
  (`Process`/`NSTask`, `posix_spawn`, `exec` from your own code). Do
  **not** launch the daemon via `open(1)` or `NSWorkspace`: that hands it
  to LaunchServices and breaks inheritance.
- Give the daemon a private socket and wait until it is accepting connections.
- Spawn `cua-driver mcp --embedded --socket <path>` and speak MCP over that
  proxy's stdin/stdout (line-delimited JSON-RPC). The proxy never executes
  tools; the host-owned daemon does.
- Request Accessibility and Screen Recording **from your app** before (or
  after: the driver just reports "not granted" until then) starting the
  driver, using `AXIsProcessTrustedWithOptions([kAXTrustedCheckOptionPrompt: true])`
  and `CGRequestScreenCaptureAccess()`.

Only the exact value `CUA_DRIVER_EMBEDDED=1` enables embedded mode; anything
else is ignored (fail-safe). `--host-bundle-id` is an advisory label echoed
in `check_permissions` output and logs: it is **not** a trust signal; trust
comes from the OS responsibility chain, so there is nothing to spoof by
setting it.

## Choosing the agent permission mode

Embedded hosts own their user-facing permission experience, but they must
select Cua Driver's immutable runtime mode at trusted launch. The choices are:

- `standard`: promptless routine automation, with explicit host authorization
  only for residual boundaries such as an existing logged-in Chromium profile.
- `bounded`: unattended work inside an approved tool and resource manifest.
- `unrestricted`: no Cua runtime approvals; use only when the host accepts the
  consequences of prompt injection and unintended actions.

Direct SDK hosts may install `DriverAuthorizationHost` for residual
standard-mode decisions and `DriverActivityObserver` for content-free action
events. Cua Driver does not render its own authorization modal or banner.

For unrestricted embedding, use the explicit two-part environment contract:

```sh
CUA_DRIVER_EMBEDDED=1 \
CUA_DRIVER_PERMISSION_MODE=unrestricted \
CUA_DRIVER_DANGEROUSLY_BYPASS_APPROVALS=1 \
  cua-driver serve --embedded --socket /tmp/yourapp-cua.sock
```

Both values are required and contradictory values fail before the daemon
binds. They belong in trusted launcher configuration; never expose either as
an agent-settable MCP or raw-socket argument. Interactive operators can use
the equivalent single CLI shortcut, `--dangerously-bypass-approvals`, which
selects unrestricted mode and records the acknowledgement.

### Node and Electron daemon hosts

Use the embedded host in `@trycua/cua-driver` instead of implementing process
and socket management in every host. It starts a private daemon directly, waits
until its socket accepts connections, returns SDK and MCP connection details,
and owns restart and cleanup:

```ts
import { CuaDriver, EmbeddedCuaDriverHost } from '@trycua/cua-driver';

const embedded = new EmbeddedCuaDriverHost(
  '/path/inside/YourApp.app/Contents/Resources/cua-driver',
  'com.example.your-app'
);
const connection = await embedded.start();
const driver = CuaDriver.connect(connection.socketPath);
// Application calls use driver; an agent runtime uses connection.mcp.
driver.uniffiDestroy();
await embedded.stop();
embedded.uniffiDestroy();
```

The package does not install or bundle cua-driver. Ship a compatible executable
outside Electron's ASAR archive, preserve its executable bit, and sign the
nested executable before signing and notarizing the enclosing macOS app.
Electron main processes can use the package's `/electron` entry point for
low-level Accessibility and Screen Recording requests after `app.whenReady()`;
the calls run as the importing host, not the child driver. The host still owns
permission UI, status, and restart policy. These functions use the same
generated Rust SDK; there is no second native FFI dependency. Some macOS
releases refuse to raise a Screen Recording prompt; in that case, open the
Screen Recording settings pane with
`openMacOSScreenRecordingSettings()`, ask the user to add the host app, and
start the driver only after both checks return true.

Destroy the SDK client and call `await embedded.stop()` from every orderly
shutdown path. If grants change, destroy the SDK client, call
`embedded.restart()`, and reconnect. Electron hosts must defer their first
`before-quit` event until cleanup completes because asynchronous cleanup cannot
run after the host process exits. Normal OpenClaw
gateway and Hermes YAML configurations remain standalone integrations; use the
package only when their signed Node or Electron app process directly owns the
daemon child.

### Lifecycle rules

- Concurrent `start()` calls coalesce into one daemon generation.
- Treat `connection` as generation-scoped. After `restart()`, destroy old SDK
  clients and MCP proxies and reconnect from the newly returned descriptor.
- Stop new work, end sessions, close proxies/clients, then await `stop()`.
  `stop()` is idempotent and cancels an in-progress start.
- Observe unexpected termination with `waitForExit(generation)` in Node or
  `wait_for_exit(generation)` in Python. Never blindly replay an action whose
  completion is unknown.
- The Rust owner holds a parent-liveness pipe, so host death closes the daemon;
  orderly shutdown should still await `stop()`.
- Capture modality belongs to each observation or action target, not to the
  lifecycle session. One embedded daemon can concurrently serve exact window
  and desktop calls without changing session state.
- Permission changes require destroying clients, restarting the daemon, and
  reconnecting. A connection from the old generation is never reusable.

## Bounding the post-action window observation

The driver listens for desktop events throughout its lifetime. An input
result can describe a new window, menu, dialog or foreground change observed
before the report closes. A later action from the same caller for the same
process can mention a recent window event separately. That event cannot
confirm either action. If the next step depends on a specific effect, read
it back with `getState()` or `waitFor()`.

Set `CUA_DRIVER_WINDOW_CHANGE_TIMEOUT_MS` at trusted launch to limit the
report and late attribution. The embedded host accepts it in its environment
allowlist. Use whole milliseconds from 0 through 10000. Larger values are
clamped. Missing or invalid values use 1000 on macOS and 800 on X11.
`CUA_DRIVER_WINDOW_CHANGE_POLL_MS` remains accepted for compatibility and
has no effect. Desktop events now wake the reader.

```sh
CUA_DRIVER_EMBEDDED=1 \
CUA_DRIVER_WINDOW_CHANGE_TIMEOUT_MS=200 \
  cua-driver serve --embedded --socket /tmp/yourapp-cua.sock
```

### Steps inside `run_steps` and live sessions

The table shows what the driver waits for with default pacing. The host
timeout caps these waits. Native input, focus confirmation and menu
protection have separate deadlines.

| Action | X11 foreground when the client does not acknowledge | macOS |
| --- | --- | --- |
| Direct call or final `run_steps` step | 100 ms | Compare once immediately |
| Intermediate step | 65 ms | Compare once immediately |
| Active live observer | 65 ms | Skip the comparison |

- On X11 the driver first allows up to 60 ms for a supporting client to
  process a `_NET_WM_PING` behind the input. On acknowledgement it compares
  the target's windows immediately. Only a verified window change is
  window evidence. An application can still open a delayed dialog after
  the report closes. A timeout of `0` disables window evidence and late
  attribution. Input ownership, grab and restoration checks still apply.
- On macOS a quiet comparison returns without waiting for a notification.
  An open or dialog reported later by AX can appear in `earlier_new_windows`
  on the next action if its caller, process and visible window still match.
  The focus-steal lease can outlast the response up to the host deadline.
  The next action or driver activation ends that lease. With `0`, the
  driver skips the report and releases this lease immediately. The
  separate target-process guard still covers the action and a 50 ms
  grace period for background targets.
- Windows uses desktop notifications for invalidation. It has no
  synchronous window-change report.

Set `CUA_DRIVER_BATCH_PACING=full` to wait for a macOS window change for up
to 95 ms on any step, including a direct or live call. Notifications wake
this wait, and a final comparison runs at the deadline. On X11 the same
setting requests the host deadline even after acknowledgement. Borrowed
focus still expires at its own deadline.

### Skipping the report wait per call (macOS)

`click`, `drag`, `scroll`, `type_text`,
`press_key` and `set_value` accept `post_action_wait`.
Omitting it or passing `"default"` keeps the behavior above. Passing
`"none"` skips the comparison even with full pacing. The result identifies
the skipped observation with `Window changes not observed: post_action_wait "none"
returned without waiting.` The focus-steal lease can still protect the
remaining interval without blocking admission of the next desktop action.
Linux and Windows reject this argument with `invalid_arguments`.

## Pacing synthesized keystrokes (macOS)

The macOS keyboard adapter waits a fixed gap between each key down and up and
between consecutive keys. For `type_text` and `press_key`, that gap
is most of the call's latency. A host whose targets accept faster input can
shorten it at trusted launch with one variable, in the same environment as the
window-observation variables above. `EmbeddedCuaDriverHost` admits it too:

| Variable                | Meaning                                         | Default | Accepted range                                        |
| ----------------------- | ----------------------------------------------- | ------- | ----------------------------------------------------- |
| `CUA_DRIVER_KEY_GAP_MS` | Gap between synthesized key events, per event.  | 8       | 2 to 100; smaller values are raised, larger clamped   |

Unset, empty, or unparsable values keep the default. No tool argument can
change the gap. An explicit `type_text` `delay_ms` still applies on top of it.

- **macOS only.** Linux and Windows use their own input pacing and ignore
  this variable.
- **What a shorter gap costs.** Some targets coalesce or drop key events that
  arrive back to back, most often remote-input forwarders and apps under heavy
  load. Read the field back after typing before relying on a low value for a
  new target. The 2 ms floor exists because `0` posts events with no gap at all.

## Waits around background mouse events (macOS)

Before a background mouse gesture, the driver asks the target app for its
state. If the app confirms the state that the gesture needs, the driver sends
the events without the fixed waits between them. If not, the driver waits as
before. The question is asked before the first event, so no event is ever sent
twice.

| Gesture | State that the app must confirm | Waits that remain |
| --- | --- | --- |
| Left click, double click | It is active | None |
| Drag | It is active | `duration_ms`, 30 ms after the press, 50 ms at the drop point, and up to 100 ms after the release to notice a drag-and-drop session |
| Right click, middle click, wheel | It answers | None |

A drag also waits before its release while the user holds a mouse button, for at
most 2 seconds. WebKit reads the held buttons from the hardware and would take
the release for one more move.

A value set with `CUA_DRIVER_MOUSE_PRIMER_MS` still applies to right clicks,
middle clicks and the wheel, and one set with `CUA_DRIVER_CLICK_GAP_MS` to
right and middle clicks. A wheel event for a window with
`delivery_mode:"foreground"` takes the same route and follows the same rule.

After a click without those waits, only an action that needs a wait pays for
it:

- `type_text` and `press_key` wait up to 500 ms for the clicked text field to
  report the keyboard focus. This applies when the click had a `window_id`.
- A wheel event, a window or display screenshot, an accessibility tree read,
  and keys for anything but a text field start no sooner than 165 ms after the
  click.
- Any other background action starts no sooner than 50 ms after the click.
- A click starts no sooner than 165 ms after the last key or wheel event.

Set `CUA_DRIVER_INPUT_PACING=fixed` at trusted launch to always use the fixed
waits. `EmbeddedCuaDriverHost` admits this variable too. Linux and Windows
ignore it.
## Yielding to the person at the machine (macOS)

Set `CUA_DRIVER_HUMAN_PREEMPTION=1` at trusted launch to make agent input give
way to the person using the Mac, and to let them stop the agent by pressing
Escape twice. It is off by default. `EmbeddedCuaDriverHost` admits it. Linux
and Windows ignore it.

The driver needs Input Monitoring to see the person's input. It only checks for
the permission and never prompts, so your app has to request it. Without the
permission, input is delivered as if the variable were unset.

While it is on, an action the driver refuses has sent nothing. The result's
`code` says why:

| `code`                                  | Meaning                                                                                   | What to do                                                      |
| --------------------------------------- | ----------------------------------------------------------------------------------------- | --------------------------------------------------------------- |
| `human_preempted`                       | The person used the pointer in the last 350 ms, or clicked, scrolled or typed in the last 500 ms. | Wait `quiet_period_remaining_ms`, then retry.                   |
| `reobserve_required_after_interruption` | The person used the machine since this session last read the window, and the action is addressed by pixel or is a later step of a `run_steps` batch. | Read the window, then plan again.                               |
| `double_escape_abort`                   | The person pressed Escape twice within 400 ms.                                            | Read the window and check with the person before acting again.   |

- **What a double Escape stops.** Every session. A gesture in progress stops at
  its next event, and the driver releases the keys and buttons it holds down. A
  request that was running, including a `run_steps` batch, sends nothing more:
  no input, accessibility action, window activation, browser command, script or
  app launch. Giving focus back and closing a menu the driver opened still
  happen.
- **What it cannot take back.** A script, app launch or browser command that was
  already handed over runs to its end.
- **What it leaves alone.** An interactive input session passes on input that a
  person sends, so it keeps running.
- **Browsers and apps.** Preparing a browser, commands that act on a page,
  `launch_app` and `kill_app` are refused only after a double Escape. They do not
  wait for the person to stop using the machine.
- **How a session continues.** It has to be refused with `double_escape_abort`
  and then read the window with `get_window_state` or `get_desktop_state`, or a
  browser page (`Accessibility.getFullAXTree` or `Page.captureScreenshot`).
  After a page read, an action addressed by pixel still needs a read of the
  window. Each session does this for itself, and so does each connection that
  uses it. A `cua-driver call` without a `session` is a new session every time,
  so it stays refused: name one to continue.
- **Secure input.** While an app has macOS secure input on, for example in a
  password field, macOS does not report key presses to the driver. A double
  Escape is not seen then.

## The `screencapture` fallback (macOS)

When ScreenCaptureKit cannot capture a window, the driver can fall back to
`/usr/sbin/screencapture`, always by that absolute path. The tool is a separate
process: macOS checks its privacy access against the host app, so it can raise
prompts such as Microphone under the host's name, and it writes the capture to
a temporary file. `CUA_DRIVER_DISABLE_SCREENCAPTURE` decides whether the driver
starts it. `EmbeddedCuaDriverHost` admits it:

| Value       | Effect                                                                 |
| ----------- | ---------------------------------------------------------------------- |
| `1`         | Never start `screencapture`.                                           |
| `0`         | Allow it.                                                              |
| unset/other | Off for an embedded driver and the SDK's private worker; on otherwise. |

With the tool off, window captures use only ScreenCaptureKit and the SkyLight
route, and display captures only ScreenCaptureKit.

Measured on macOS 27 with TextEdit in the background, typing a 185-character
ASCII sentence through the PID-routed key path took about 3650 ms at the default
and about 980 ms at `2`. All ten read-backs (five per value) matched exactly.

## What embedded mode changes (and what it doesn't)

|                                               | Standalone                    | Embedded (`CUA_DRIVER_EMBEDDED=1`)     |
| --------------------------------------------- | ----------------------------- | -------------------------------------- |
| Responsibility disclaim re-exec               | ON (owns its TCC identity)    | OFF (stays in the host's chain)        |
| Tool execution process                        | `serve` daemon                | host-spawned `serve --embedded` daemon |
| Daemon auto-relaunch of the installed app     | Yes, when installed           | Never (would leave the host's chain)   |
| TCC identity                                  | `com.trycua.driver`           | the host app                           |
| Permission prompts / startup gate             | May prompt once               | **Never prompts**                      |
| Settings → Privacy & Security entries         | CuaDriver                     | your app only                          |
| `check_permissions` `source.attribution`      | `driver-daemon` (or `caller`) | `host`                                 |
| Overlay, background input, capture, all tools | full                          | full, identical                       |

Everything else is unchanged: the agent-cursor overlay, background (no-focus-steal)
clicking and typing, AX tree reads, and per-window screenshots.
When embedded mode is off, nothing in this feature is active: standalone
behavior is byte-for-byte what it was.

## The responsibility-chain requirement, exactly

The host must be the responsible process for the driver. That holds
automatically when you spawn the `serve` daemon directly and embedded mode
is on. If the daemon were allowed to disclaim (standalone behavior), macOS
would treat it as its own responsible process: your user would get a _second_ prompt
attributed to the driver binary, a second Settings entry, and capture/AX
would fail until that second grant. That is the exact experience embedding exists
to eliminate. Embedded mode short-circuits the disclaim re-exec
(`responsibility.rs`) and the installed-app daemon relaunch. MCP is
always a proxy, so the embedded daemon remains the single process that checks
TCC and executes tools.

### App + gateway architectures

`--embedded` does not transfer a GUI app's permissions to the driver; it
only keeps the driver inside its **spawner's** TCC responsibility chain. If
your product has a GUI app that owns the macOS grants and a separate
gateway, daemon, or Node process that spawns MCP servers, registering
`cua-driver serve --embedded` with the gateway makes the daemon inherit the
gateway's identity, not the app's. Spawn the daemon from the GUI app itself;
gateways may connect an MCP proxy to the app-owned private socket.

```text
Wrong (inherits the gateway's identity):        Right:

gateway / node daemon                           YourApp.app
  └─ cua-driver serve --embedded                  ├─ cua-driver serve --embedded
                                                  └─ cua-driver mcp --embedded
                                                     --socket <private-path>
```

`health_report(include=["bundle_identity"])` detects this wiring error by
resolving the daemon's direct parent through macOS. It fails when the parent
is not an identifiable app or when its observed bundle identifier differs
from `CUA_DRIVER_HOST_BUNDLE_ID`. `check_permissions.source.attribution`
still describes the configured mode; use the two reports together when
diagnosing embedding.

## Reading `check_permissions` from the host

Call the `check_permissions` tool over MCP. In embedded mode it never raises
a dialog (the `prompt` argument is ignored) and returns:

```json
{
  "accessibility": true,
  "screen_recording": true,
  "screen_recording_capturable": null,
  "direct_capture_status": "not_checked",
  "source": {
    "attribution": "host",
    "host_bundle_id": "com.yourco.yourapp",
    "embedded": true,
    "pid": 12345,
    "parent_pid": 12300,
    "responsible_pid": 12300,
    "responsible_executable": "/Applications/YourApp.app/Contents/MacOS/YourApp",
    "responsible_bundle_id": "com.yourco.yourapp",
    "executable": "/path/to/cua-driver",
    "disclaim_env": false,
    "note": "Embedded mode: these booleans reflect the HOST app's TCC grant…"
  }
}
```

- `accessibility` / `screen_recording`: the live TCC state _of your app's
  grant_, answered from inside the driver process (which shares your
  identity). If both are true, it is safe to drive the desktop.
- `screen_recording_capturable` / `direct_capture_status`: embedded
  `check_permissions` is read-only and never runs Tahoe's prompt-capable
  ScreenCaptureKit probe, so these are `null` / `not_checked`. The host owns
  the permission UX and should verify pixels with an explicit screenshot or
  capture operation after explaining the prompt.
- `source.attribution` values:
  - `host`: embedded mode; booleans reflect the host's grant. What you
    should always see when embedding.
  - `driver-daemon`: standalone daemon owning `com.trycua.driver`. If you
    see this while embedding, embedded mode is not actually set.
  - `caller`: a non-embedded launch that macOS does not charge to the
    driver bundle: the binary run from a terminal, or the bundle daemon
    started inside another app's process tree. Booleans reflect that app's
    grants; `responsible_bundle_id` / `responsible_executable` name it.

If a permission is missing, the correct reaction is: **the host requests
it** (the two API calls above), then re-calls `check_permissions`. The
driver never owns the host's OS permission experience.

Heads-up on grant timing: macOS caches TCC answers per process. If your app
requests/receives the grants _after_ the driver child is already running,
restart the driver child so it re-queries with a fresh cache.

## Minimal host example (copy-paste)

The file below is the complete reference host: mirrored verbatim from
`libs/cua-driver/rust/examples/embedded-host-macos/ExampleAgentHarness.swift`
in the cua repo (which also has a build-and-run `demo.sh` covering the
TCC-reset flow).
It requests the two grants as the host, spawns an embedded daemon plus an MCP
proxy, and runs the whole demo sequence: attribution check, background screenshot,
background AX read, agent-cursor glide.

`ExampleAgentHarness.swift`:

```swift
// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

// ExampleAgentHarness: minimal reference host for embedding cua-driver.
// Mirrored verbatim in Skills/cua-driver/EMBEDDING.md ("Minimal host
// example"): keep the two in sync.
//
// Runs the one-grant demo sequence from EMBEDDING.md end to end:
//   1. Requests Accessibility + Screen Recording AS THE HOST (the only
//      prompts the user ever sees), then
//   2. spawns an embedded cua-driver daemon plus its stdio MCP proxy and
//      verifies attribution, takes a background screenshot,
//      reads a background app's window state, and glides the agent-cursor
//      overlay, with zero driver-side prompts.
//
// Launched via `open` (see demo.sh) the app has no terminal, so all
// output also goes to /tmp/cua-embedded-demo.log.

import Foundation
import ApplicationServices
import CoreGraphics

let logPath = "/tmp/cua-embedded-demo.log"
FileManager.default.createFile(atPath: logPath, contents: nil)
let logFile = FileHandle(forWritingAtPath: logPath)!
func log(_ line: String) {
    print(line)
    logFile.write((line + "\n").data(using: .utf8)!)
}

// 1. Request both grants AS THE HOST: the only prompts in the whole flow.
let axOpts = ["AXTrustedCheckOptionPrompt": true] as CFDictionary
let ax = AXIsProcessTrustedWithOptions(axOpts)
let sr = CGRequestScreenCaptureAccess()
log("host grants, accessibility: \(ax), screen recording: \(sr)")
// Keep going even without grants: the run registers BOTH rows in one pass
// (the AX request above, plus, on newer macOS, where the app only appears
// in the Screen Recording pane after a real ScreenCaptureKit attempt, the
// embedded driver's live probe below, registered as THE HOST, which is the
// point of embedding). Grant both in one Settings visit, then re-run.
if !ax || !sr {
    log("after this run: grant the missing item(s) in System Settings, then re-run")
}

// 2. Spawn the daemon as a DIRECT child (never via `open`/NSWorkspace:
//    that breaks responsibility inheritance), then attach an MCP proxy.
let driverPath = ProcessInfo.processInfo.environment["CUA_DRIVER_PATH"]
    ?? "/usr/local/bin/cua-driver"
let socketPath = "/tmp/cua-embedded-\(ProcessInfo.processInfo.processIdentifier).sock"
var env = ProcessInfo.processInfo.environment
env["CUA_DRIVER_EMBEDDED"] = "1"
env["CUA_DRIVER_HOST_BUNDLE_ID"] = Bundle.main.bundleIdentifier ?? ""

let daemon = Process()
daemon.executableURL = URL(fileURLWithPath: driverPath)
daemon.arguments = ["serve", "--embedded", "--socket", socketPath]
daemon.environment = env
daemon.standardOutput = logFile
daemon.standardError = logFile
try daemon.run()

let deadline = Date().addingTimeInterval(10)
while !FileManager.default.fileExists(atPath: socketPath) && Date() < deadline {
    Thread.sleep(forTimeInterval: 0.05)
}
guard FileManager.default.fileExists(atPath: socketPath) else {
    log("embedded daemon did not create \(socketPath)")
    daemon.terminate()
    exit(1)
}

let driver = Process()
driver.executableURL = URL(fileURLWithPath: driverPath)
driver.arguments = ["mcp", "--embedded", "--socket", socketPath]
driver.environment = env
let toDriver = Pipe(), fromDriver = Pipe()
driver.standardInput = toDriver
driver.standardOutput = fromDriver
try driver.run()

// 3. Line-delimited JSON-RPC 2.0 over the child's stdio.
var buffer = Data()
func send(_ obj: [String: Any]) {
    var data = try! JSONSerialization.data(withJSONObject: obj)
    data.append(0x0A)
    toDriver.fileHandleForWriting.write(data)
}
func readMessage() -> [String: Any] {
    while true {
        if let nl = buffer.firstIndex(of: 0x0A) {
            let line = buffer.subdata(in: buffer.startIndex..<nl)
            buffer.removeSubrange(buffer.startIndex...nl)
            if line.isEmpty { continue }
            return (try? JSONSerialization.jsonObject(with: line)) as? [String: Any] ?? [:]
        }
        let chunk = fromDriver.fileHandleForReading.availableData
        if chunk.isEmpty { log("driver exited unexpectedly"); exit(1) }
        buffer.append(chunk)
    }
}
var nextId = 0
func call(_ tool: String, _ args: [String: Any] = [:]) -> [String: Any] {
    nextId += 1
    send(["jsonrpc": "2.0", "id": nextId, "method": "tools/call",
          "params": ["name": tool, "arguments": args]])
    while true {
        let msg = readMessage()
        if msg["id"] as? Int == nextId {
            if let error = msg["error"] as? [String: Any] {
                log("RPC error for \(tool): \(error)")
            }
            return msg["result"] as? [String: Any] ?? [:]
        }
    }
}

nextId += 1
send(["jsonrpc": "2.0", "id": nextId, "method": "initialize", "params": [
    "protocolVersion": "2024-11-05", "capabilities": [:],
    "clientInfo": ["name": "ExampleAgentHarness", "version": "0.1"]]])
_ = readMessage()
send(["jsonrpc": "2.0", "method": "notifications/initialized"])
log("embedded cua-driver daemon + proxy started (\(driverPath)): no driver prompt should have appeared")

// 4. health_report must observe this actual parent app, and
//    check_permissions must report host attribution and matching TCC results.
let health = call("health_report", ["include": ["bundle_identity"]])
let healthStructured = health["structuredContent"] as? [String: Any] ?? [:]
let healthChecks = healthStructured["checks"] as? [[String: Any]] ?? []
let identity = healthChecks.first { $0["name"] as? String == "bundle_identity" } ?? [:]
let identityData = identity["data"] as? [String: Any] ?? [:]
let hostBundleId = Bundle.main.bundleIdentifier ?? ""
let identityOk = identity["status"] as? String == "pass" &&
    identityData["bundle_identifier"] as? String == hostBundleId &&
    identityData["identity_source"] as? String == "parent_application" &&
    (identityData["parent_process_id"] as? Int) == Int(ProcessInfo.processInfo.processIdentifier)
log("health_report: bundle_identity: \(identity["status"] ?? "?"), " +
    "observed host: \(identityData["bundle_identifier"] ?? "?") (want: \(hostBundleId))")

let perms = call("check_permissions")
let structured = perms["structuredContent"] as? [String: Any] ?? [:]
let source = structured["source"] as? [String: Any] ?? [:]
let attribution = source["attribution"] as? String ?? "?"
let permissionsMatchHost = structured["accessibility"] as? Bool == ax &&
    structured["screen_recording"] as? Bool == sr
log("check_permissions: attribution: \(attribution) (want: host), " +
    "TCC matches host: \(permissionsMatchHost), " +
    "capturable: \(structured["screen_recording_capturable"] ?? "?")")

// 5. Background AX read + window screenshot: proves both grants
//    inherited without focusing anything. launch_app resolves pid +
//    windows without foregrounding; get_window_state returns the AX
//    element tree AND a screenshot of the (background) window.
let launch = call("launch_app", ["bundle_id": "com.apple.finder"])
let launched = launch["structuredContent"] as? [String: Any] ?? [:]
let pid = launched["pid"] as? Int ?? 0
let windows = launched["windows"] as? [[String: Any]] ?? []
let windowId = windows.first?["window_id"] as? Int ?? 0
log("launch_app(Finder): pid: \(pid), windows: \(windows.count)")

let state = call("get_window_state", ["pid": pid, "window_id": windowId])
let images = (state["content"] as? [[String: Any]] ?? [])
    .filter { $0["type"] as? String == "image" }
let hasTree = (state["structuredContent"] as? [String: Any])?["elements"] != nil
log("get_window_state(Finder): tree: \(hasTree ? "ok" : "EMPTY"), " +
    "screenshot: \(images.count) image(s) (want: ≥1)")

// 6. Agent-cursor glide: shows the overlay, no real-pointer move.
log("watch the agent cursor glide now (no real-pointer move)…")
let cursor1 = call("click", ["button": "none", "x": 200, "y": 200])
Thread.sleep(forTimeInterval: 2)
let cursor2 = call("click", ["button": "none", "x": 900, "y": 500])
Thread.sleep(forTimeInterval: 2)
let cursorOk = (cursor1["isError"] as? Bool) != true &&
    (cursor2["isError"] as? Bool) != true
log("hover: \(cursorOk ? "ok" : "FAILED")")

let pass = identityOk && attribution == "host" && permissionsMatchHost &&
    !images.isEmpty && hasTree && cursorOk
log(pass ? "DEMO COMPLETE: PASS" : "DEMO COMPLETE: FAIL")
driver.terminate()
daemon.terminate()
exit(pass ? 0 : 1)
```

Build it as a signed app bundle (a stable signing identity is what keys
the TCC grant rows to your app):

```sh
mkdir -p ExampleAgentHarness.app/Contents/MacOS
swiftc -O ExampleAgentHarness.swift \
  -o ExampleAgentHarness.app/Contents/MacOS/ExampleAgentHarness \
  -framework ApplicationServices
printf '%s\n' '<?xml version="1.0" encoding="UTF-8"?>' \
  '<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">' \
  '<plist version="1.0"><dict>' \
  '<key>CFBundleExecutable</key><string>ExampleAgentHarness</string>' \
  '<key>CFBundleIdentifier</key><string>com.trycua.example-agent-harness</string>' \
  '<key>CFBundlePackageType</key><string>APPL</string>' \
  '</dict></plist>' > ExampleAgentHarness.app/Contents/Info.plist
codesign --force --sign - ExampleAgentHarness.app   # use your Developer ID in production
open ExampleAgentHarness.app   # `open` is correct HERE: the HOST must be its own responsible process
tail -f /tmp/cua-embedded-demo.log
```

## Troubleshooting

**"I still get a second permission prompt / a second Settings entry."**
Embedded mode is not in effect for the process doing the TCC check. Causes,
in order of likelihood: (a) `CUA_DRIVER_EMBEDDED` is not exactly `1`, or was
set on your app but not passed into the daemon child's environment; (b) the daemon
was launched via `open(1)` / `NSWorkspace` instead of spawned directly, so
it is its own responsible process; (c) the MCP proxy connected to an old standalone `CuaDriver.app` daemon. Check
`check_permissions` → `source.attribution` (must be `host`) and verify
that the proxy uses the host's private socket. To see exactly which identity macOS is charging,
run: `log stream --debug --predicate 'subsystem == "com.apple.TCC" AND
eventMessage BEGINSWITH "AttributionChain"'` and trigger the action again.

**"Screenshots come back black even though `screen_recording: true`."**
The read-only permission check cannot verify direct ScreenCaptureKit access
without risking a system dialog. Exercise an explicit screenshot only after
the host has explained the OS permission. If that fails, the grant may not
belong to the driver's current responsible identity, may have been reset, or
the driver may have escaped the host's chain (see the previous item). Restart
the driver child after any grant change: TCC answers are cached per process.

**"The AX tree comes back empty / clicks do nothing."**
`AXIsProcessTrusted()` is false for the effective identity. The host hasn't
been granted Accessibility, or was granted it _after_ the driver child
started (per-process cache again: restart the child), or the app was
re-signed/moved so the existing grant row no longer matches it (remove and
re-add it in System Settings, or `tccutil reset Accessibility <your-bundle-id>`
and re-grant).

**"It worked, then stopped after I updated/re-signed my app."**
TCC grant rows are keyed to the app's code-signing identity. A signature
change can orphan the old row. Reset and re-grant:
`tccutil reset Accessibility com.yourco.yourapp && tccutil reset ScreenCapture com.yourco.yourapp`.

## Platform notes (Windows / Linux)

Embedding also works on Windows and Linux (X11) with **no per-app permission
ceremony**. The host still spawns a daemon in the intended interactive session
or desktop, then points MCP and CLI adapters at its private socket. The
one-grant inheritance story in this guide is macOS-specific because macOS is
the platform where Accessibility and Screen Recording grants follow the
responsibility chain.

Two known exceptions:

- **Windows, elevated / UWP targets**: pixel or SendInput delivery into a
  higher-integrity target requires an interactively launched High-IL daemon
  (the installed autostart task uses `RunLevel=Highest`). The
  `cua-driver-uia` pipe is a reserved, default-off daemon-internal boundary;
  embedding hosts and other public clients must not launch or connect to it.
- **Linux Wayland** (compositor-specific): capture goes through XDG desktop
  portals, which prompt per-session at capture time and cannot be
  pre-granted by the host. X11 has no portal gate.
