# cua-driver TypeScript SDK

Rust-backed TypeScript/Node SDK for Cua Driver client applications.

## Product boundary

The package root exposes the native SDK:

```ts
import { CuaDriver } from "@trycua/cua-driver"
```

`EmbeddedCuaDriverHost` is exported from both the package root and the
organizational `/embedded` entrypoint; they are the same generated Rust object.
The `/electron` entrypoint is a thin compatibility naming layer over the same
generated macOS permission functions. The package does not contain a TypeScript
MCP protocol implementation. Agents already have runtime-neutral MCP clients
and should configure the executable directly:

```text
cua-driver mcp
```

The removed pre-release MCP facade used `CuaDriver.stdio()`, `*Args`
interfaces, and a TypeScript stdio transport. Application code imports the
typed Rust-backed SDK shown below; agent code supplies `cua-driver mcp` to its
agent SDK.

## SDK example

```ts
import {
  CuaDriver,
  EndSessionInput,
  GetDesktopStateInput,
  SetAgentCursorInput,
  StartSessionInput,
} from "@trycua/cua-driver"

const driver = CuaDriver.create(undefined) // same process; no daemon
await driver.startSession(
  StartSessionInput.new({
    session: "demo",
  }),
)

try {
  await driver.setAgentCursor(
    SetAgentCursorInput.new({ session: "demo", enabled: true }),
  )
  const desktop = await driver.getDesktopState(
    GetDesktopStateInput.new({ session: "demo" }),
  )
  console.log(desktop.images[0]?.mimeType)
} finally {
  await driver.endSession(EndSessionInput.new({ session: "demo" }))
  await driver.shutdown()
  if ('uniffiDestroy' in driver && typeof driver.uniffiDestroy === 'function') {
    driver.uniffiDestroy()
  }
}
```

SDK operations are asynchronous and require a native library matching the host
OS and architecture. The macOS native package requires macOS 13 or newer.
Desktop observations return a typed `ToolResult` with text,
images, verification/error metadata, and `structuredJson` / `rawJson` for
platform-extensible results. Session lifecycle calls return dedicated generated
records.

`startSession` is optional for ordinary calls. The runtime creates one
implicit session for this SDK transport and reuses it until shutdown, explicit
end, or five minutes of inactivity. Use a named session when application code
needs to configure or inspect that run explicitly.

The agent cursor is session-owned and initializes on the first cursor-bearing
action, including `hover`. Each session has its own
color, and the sanitized public session name shows in a badge below the pointer
while several cursors are on screen.

## Typed native-window migration

The next breaking release adds typed app and window discovery, window snapshots,
and token-based clicks. Version 0.25 supports native-window operations through
the generic tool surface; it does not expose this typed window API. Upgrade the
bindings and native library together.

`listApps` returns `ListAppsOutput`, `listWindows` returns `ListWindowsOutput`,
and `getWindowState` returns `WindowStateOutput`. `click` takes a required exact
target, a coordinate or element-token position, and an explicit delivery mode.
It returns `ActionResult` directly and raises `DriverError.Tool` on refusal.
Other action methods retain `ToolResult`.

Select a unique app and window, resolve an element from a fresh snapshot, request
background delivery explicitly, then capture again to verify the intended UI
change. An unsupported background route must not trigger an automatic foreground
retry. Refresh stale tokens from the same exact window.

Window IDs are `bigint`; do not convert them to `number`.

See the [migration guide](../docs/native-window-sdk-migration.md) for input and
return-type changes, and the [complete Python and TypeScript examples](https://cua.ai/docs/cua-driver/guides/use-the-sdk)
for discovery, token selection, verification, and shutdown.

## Policy hook

Your application decides what the driver may do. Pass fixed limits and a hook when
you create the runtime. The hook sees every action, and every step of a batch,
before the operating system does:

```ts
import { CuaDriver, DriverPolicyDecision, type DriverPolicyHook } from '@trycua/cua-driver';

const hook: DriverPolicyHook = {
  async decide(action) {
    return action.elementLabel?.includes('Send')
      ? new DriverPolicyDecision.RequireConfirmation({ reason: 'Send this message?' })
      : new DriverPolicyDecision.Allow();
  },
  async confirm(action, reason) {
    return askTheUser(reason);
  },
};
declare function askTheUser(reason: string): Promise<boolean>;

const driver = CuaDriver.createConfiguredWithPolicyHook(
  {
    policy: {
      desktop: false,
      foreground: true,
      existingBrowserProfiles: false,
      securityPrompts: false,
      disabledTools: [],
      excludedApps: undefined,
    },
  },
  hook
);
```

An error in the hook, or no answer in time, refuses the action. Actions can hold typed
text and control labels: don't log them, and don't hand them to a model.

`CuaDriver.createConfiguredWithActivityObserver(options, observer)` reports actions,
refusals and sessions without their content. An observer can't change a result. Use
`createConfiguredWithHostIntegrations` for a hook and an observer together.

See the [SDK reference](https://cua.ai/docs/cua-driver/guides/use-the-sdk#constructors)
for every limit and field.

`CuaDriver.connect(socketPath)` remains available while existing applications
migrate. It exposes the same methods over the installed daemon, but it does not
provide a second SDK contract.

`shutdown()` closes admission, waits for already admitted operations to finish,
and is idempotent. Calls started after shutdown reject with `DriverError`.
`uniffiDestroy()` releases the binding handle, but orderly applications should
await `shutdown()` first.

## Daemon-backed MCP hosts

A signed desktop application that must also expose MCP to an external agent can
bundle `cua-driver`, start it as a direct child, and connect both application
code and its agent runtime to the same private daemon:

```ts
import { CuaDriver, EmbeddedCuaDriverHost } from "@trycua/cua-driver"

const embedded = new EmbeddedCuaDriverHost(
  "/path/inside/YourApp.app/Contents/Resources/cua-driver",
  "com.example.your-app",
)

try {
  const connection = await embedded.start()
  const driver = CuaDriver.connect(connection.socketPath)
  try {
    // Application calls use driver; an agent runtime uses connection.mcp.
  } finally {
    if ('uniffiDestroy' in driver && typeof driver.uniffiDestroy === 'function') {
      driver.uniffiDestroy()
    }
  }
} finally {
  await embedded.stop()
  embedded.uniffiDestroy()
}
```

On macOS, the application must spawn the daemon from the process that owns the
Accessibility and Screen Recording grants. Launching through a gateway,
terminal, `open`, or `NSWorkspace` changes the responsibility chain.

Electron main processes can call the permission primitives after
`app.whenReady()`. These functions run in the importing host process, so macOS
attributes their requests to the host rather than to the npm package or child
driver:

```ts
import {
  hasRequiredMacOSPermissions,
  openMacOSScreenRecordingSettings,
  requestMacOSPermissions,
} from "@trycua/cua-driver/electron"

const permissions = requestMacOSPermissions()
if (!hasRequiredMacOSPermissions(permissions) && !permissions.screenRecording) {
  await openMacOSScreenRecordingSettings()
}
```

The adapter does not provide dialogs, settings rows, or onboarding policy. Do
not start the daemon until `hasRequiredMacOSPermissions()` returns true. Stop the
daemon before the host exits. If grants change while it is running, destroy all
SDK clients and MCP proxies, call `embedded.restart()`, and reconnect using the
new connection: every restart changes the generation, PID, and endpoint.

`start()` is concurrency-safe and coalesces callers. `stop()` cancels an
in-progress start and is idempotent. Treat a returned connection as valid only
for its generation, observe unexpected termination with
`waitForExit(connection.generation)`, and stop new work before teardown. The
Rust host also closes a parent-liveness pipe on normal destruction so the daemon
cannot remain orphaned after a host crash.

To start the daemon without the agent cursor overlay, create the host with
`EmbeddedCuaDriverHost.withOptions()` and set `noOverlay: true`; the host then
passes `--no-overlay` to the `serve` process it owns. The default is `false`.

For startup troubleshooting, set `captureStderr: true` on the same options. After a
failed start, `lastDiagnostics()` returns the generation-scoped final 65,536
bytes, exit code, and truncation state; a successful start clears the previous
diagnostics. Captured text is raw child stderr and can contain application data,
so do not place secrets in daemon stderr or forward diagnostics to telemetry.
When `inheritStderr` is also enabled, the host tees output on a bounded
best-effort path so a blocked terminal cannot stop diagnostic collection.

The npm package installs one optional native package selected for the current
OS and CPU. It does not bundle the `cua-driver` executable: ship that executable
outside ASAR, preserve its executable bit, and sign it before signing and
notarizing the enclosing app.

Windows native packages statically link the Microsoft C runtime, so importing
the SDK on a clean x64 or ARM64 Windows installation does not require a separate
Visual C++ Redistributable installation.

Each native package also carries Cua's copy-mode build of the pinned
`@ubjs/node` N-API runtime. Upstream `0.31.0-3` returns Rust-owned memory through
external ArrayBuffers, which Electron 20 and newer intentionally reject because
of V8's memory cage. The copy-mode runtime keeps the generated UniFFI API and
RustBuffer ownership contract unchanged, but copies at the native/JavaScript
boundary before freeing Rust-owned return buffers. Regular Node and Electron
therefore receive the same values; Electron hosts do not need to spawn or
configure the private daemon themselves.
