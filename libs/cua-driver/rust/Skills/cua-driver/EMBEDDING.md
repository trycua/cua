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

The direct runtime never presents macOS permission UI. Its permission check only
reads, and reports the host as the responsible owner. After the host changes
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
  to LaunchServices and breaks inheritance. The daemon remembers which process
  started it and refuses to start as an orphan or as a child of process 1. In
  a container, run your app under an init such as `docker run --init`. On
  Windows, set `CUA_DRIVER_EMBEDDED_HOST_PID` to your process ID.
- Give the daemon a private socket and wait until it is accepting connections.
- Spawn `cua-driver mcp --embedded --socket <path>` and speak MCP over that
  proxy's stdin/stdout (line-delimited JSON-RPC). It serves `apps`, `computer`
  and `browser`. The proxy never executes tools; the host-owned daemon does.
- Foreground and desktop input stay off for the agent unless you start the proxy
  with `--allow-foreground`, `--foreground` or `--allow-desktop`. Only your
  application can pass them: they are not tool arguments.
- Request Accessibility and Screen Recording **from your app** before (or
  after: the driver just reports "not granted" until then) starting the
  driver, using `AXIsProcessTrustedWithOptions([kAXTrustedCheckOptionPrompt: true])`
  and `CGRequestScreenCaptureAccess()`.

Only the exact value `CUA_DRIVER_EMBEDDED=1` enables embedded mode; anything
else is ignored (fail-safe). `--host-bundle-id` is an advisory label echoed
in `cua-driver permissions status --json` and logs: it is **not** a trust signal; trust
comes from the OS responsibility chain, so there is nothing to spoof by
setting it.

## Deciding what the agent may do

Cua Driver draws no approval prompts. Your application owns that experience, in
three layers. Each one can only take away from the one above it.

**1. Start options.** The `mcp` flags above, and `CUA_DRIVER_POLICY_FILE` for apps
the agent must never see or touch. An embedded driver also sends no telemetry and
never checks for updates.

**2. Fixed limits.** An SDK host passes a `DriverPolicy`: no desktop input, no
foreground input, no attaching to the user's own browser, or excluded apps.
On macOS, scripting another app is refused with `automation_consent_required`
where the system would ask the user for Automation access first, because your app
owns its prompts. Set `automation_prompts` to true to let macOS ask.

**3. A policy hook.** It sees every action and every step of a batch before the
operating system does, after Cua Driver has resolved the target. The hook
receives the verb, process and window, the control's role and label, points,
text, keys, and whether the action moves the real pointer. It answers:

| Answer | Effect |
| --- | --- |
| `Allow` | The action goes ahead |
| `Deny` | The agent is told that the host declined it, with your reason |
| `RequireConfirmation` | Cua Driver calls the hook's `confirm`, where you ask the person |

```python
from cua_driver import (
    ConfiguredDriverOptions, CuaDriver, DriverPolicy, DriverPolicyDecision, DriverPolicyHook,
)

class Rules(DriverPolicyHook):
    async def decide(self, action):
        if action.element_label and "Send" in action.element_label:
            return DriverPolicyDecision.REQUIRE_CONFIRMATION("Send this message?")
        return DriverPolicyDecision.ALLOW()

    async def confirm(self, action, reason):
        return await ask_the_user(reason)

driver = CuaDriver.create_configured_with_policy_hook(
    ConfiguredDriverOptions(policy=DriverPolicy(desktop=False)), Rules()
)
```

An error in the hook, or no answer in time, refuses the action. Actions can hold
typed text: don't log them, and don't pass them to a model.

The hook is asked about actions and reads. Opening, listing and ending a session
touches no app, so it isn't asked, and `require_hook` doesn't refuse it. Turn those
calls off with `disabled_tools` if your app needs to.

**A daemon host** passes the hook in its options: `policy_hook` on
`EmbeddedDriverHostOptions`. `start` attaches it before it returns, and the daemon
refuses every action without it from the moment it listens. To attach one yourself,
set `require_hook` there, or start `serve` with `--require-hook`. Until a hook is
attached, an embedded daemon without either runs every action.

Over the private socket, a Rust host
implements `cua_driver_core::HostPolicyHook` and calls
`cua_driver_core::ipc::policy_host::attach(path, hook)`. In another language,
connect to the socket, send `{"method":"policy_host"}`, and answer one JSON line
per question:

```text
driver → {"decide":{"id":1,"action":{"verb":"click","pid":42}}}
host   → {"decide":{"id":1,"decision":{"decision":"require_confirmation","reason":"Send mail"}}}
driver → {"confirm":{"id":2,"action":{"verb":"click","pid":42},"reason":"Send mail"}}
host   → {"confirm":{"id":2,"confirmed":true}}
```

The daemon accepts this only from the process that started it. From then on,
actions are refused whenever the host is gone. `decide` has 10 seconds and
`confirm` has 120. `{"cancel":{"id":2}}` means the caller gave up: close the prompt.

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

### Waits inside a batch

The table shows what the driver waits for with default pacing. The host
timeout caps these waits. Native input, focus confirmation and menu
protection have separate deadlines.

| Action | X11 foreground when the client does not acknowledge | macOS |
| --- | --- | --- |
| Single action or last action of a batch | 100 ms | Compare once immediately |
| Earlier action of a batch | 65 ms | Compare once immediately |
| Active live observer | 65 ms | Skip the comparison |

- On X11 the driver first allows up to 60 ms for a supporting client to
  process a `_NET_WM_PING` behind the input. On acknowledgement it compares
  the target's windows immediately. Only a verified window change is
  window evidence. An application can still open a delayed dialog after
  the report closes. A timeout of `0` disables window evidence and late
  attribution. Input ownership, grab and restoration checks still apply.
- On macOS a quiet comparison returns without waiting for a notification.
  An open or dialog reported later by AX can appear in the result text
  of the next action if its caller, process and visible window still match.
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

## Pacing synthesized keystrokes (macOS)

The macOS keyboard adapter waits a fixed gap between each key down and up and
between consecutive keys. When typing, that gap is most of the latency. A host whose targets accept faster input can
shorten it at trusted launch with one variable, in the same environment as the
window-observation variables above. `EmbeddedCuaDriverHost` admits it too:

| Variable                | Meaning                                         | Default | Accepted range                                        |
| ----------------------- | ----------------------------------------------- | ------- | ----------------------------------------------------- |
| `CUA_DRIVER_KEY_GAP_MS` | Gap between synthesized key events, per event.  | 8       | 2 to 100; smaller values are raised, larger clamped   |

Unset, empty, or unparsable values keep the default. No tool argument can
change the gap.

- **macOS only.** Linux and Windows use their own input pacing and ignore
  this variable.
- **What a shorter gap costs.** Some targets coalesce or drop key events that
  arrive back to back, most often remote-input forwarders and apps under heavy
  load. Read the field back after typing before relying on a low value for a
  new target. The 2 ms floor exists because `0` posts events with no gap at all.

Measured on macOS 27 with TextEdit in the background, typing a 185-character
ASCII sentence through the PID-routed key path took about 3650 ms at the default
and about 980 ms at `2`. All ten read-backs (five per value) matched exactly.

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

## What embedded mode changes (and what it doesn't)

|                                               | Standalone                    | Embedded (`CUA_DRIVER_EMBEDDED=1`)     |
| --------------------------------------------- | ----------------------------- | -------------------------------------- |
| Responsibility disclaim re-exec               | ON (owns its TCC identity)    | OFF (stays in the host's chain)        |
| Tool execution process                        | `serve` daemon                | host-spawned `serve --embedded` daemon |
| Daemon auto-relaunch of the installed app     | Yes, when installed           | Never (would leave the host's chain)   |
| TCC identity                                  | `com.trycua.driver`           | the host app                           |
| Permission prompts / startup gate             | May prompt once               | **Never prompts**                      |
| Settings → Privacy & Security entries         | CuaDriver                     | your app only                          |
| `source.attribution` in `permissions status`  | `driver-daemon` (or `caller`) | `host`                                 |
| Telemetry and update checks                   | As configured                 | Off                                    |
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

`cua-driver permissions status --json --socket <private-path>` shows this wiring
error: `source.responsible_bundle_id` names the app macOS actually charges, and it
must be yours.

## Reading permissions from the host

Run `cua-driver permissions status --json --socket <private-path>`, or call
`checkPermissions()` in the SDK. In embedded mode neither raises a dialog. The
result:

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
- `screen_recording_capturable` / `direct_capture_status`: the embedded
  check only reads and never runs Tahoe's prompt-capable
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
it** (the two API calls above), then checks again. The
driver never owns the host's OS permission experience.

Heads-up on grant timing: macOS caches TCC answers per process. If your app
requests/receives the grants _after_ the driver child is already running,
restart the driver child so it re-queries with a fresh cache.

## Minimal host example

`libs/cua-driver/rust/examples/embedded-host-macos/` holds a complete host in one
Swift file, `ExampleAgentHarness.swift`. It requests both grants as the host,
spawns an embedded daemon and an MCP proxy, checks that macOS charges the host,
and then shows Finder in the background. `demo.sh` builds it as a signed app
bundle and runs it from a clean permission state.

Build your own host as a signed bundle too: a stable signing identity is what
ties the grants to your app. Starting the *host* with `open` is right, because it
must be its own responsible process.

## Troubleshooting

**"I still get a second permission prompt / a second Settings entry."**
Embedded mode is not in effect for the process doing the TCC check. Causes,
in order of likelihood: (a) `CUA_DRIVER_EMBEDDED` is not exactly `1`, or was
set on your app but not passed into the daemon child's environment; (b) the daemon
was launched via `open(1)` / `NSWorkspace` instead of spawned directly, so
it is its own responsible process; (c) the MCP proxy connected to an old standalone `CuaDriver.app` daemon. Check
`cua-driver permissions status --json --socket <private-path>` → `source.attribution` (must be `host`) and verify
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
