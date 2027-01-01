import assert from "node:assert/strict"
import { spawn } from "node:child_process"
import { chmodSync, existsSync, mkdtempSync, rmSync, writeFileSync } from "node:fs"
import os from "node:os"
import path from "node:path"
import test from "node:test"
import { fileURLToPath } from "node:url"

const testDirectory = path.dirname(fileURLToPath(import.meta.url))
const libraryName =
  process.platform === "darwin"
    ? "libcua_driver_sdk.dylib"
    : process.platform === "win32"
      ? "cua_driver_sdk.dll"
      : "libcua_driver_sdk.so"
const nodeTriple =
  process.platform === "darwin"
    ? `darwin-${process.arch}`
    : process.platform === "win32"
      ? `win32-${process.arch}-msvc`
      : `linux-${process.arch}-${process.report.getReport().header.glibcVersionRuntime ? "gnu" : "musl"}`
const library = path.resolve(
  testDirectory,
  "../node_modules/@trycua",
  `cua-driver-${nodeTriple}`,
  libraryName,
)

if (process.env.CUA_DRIVER_REQUIRE_UNIFFI === "1" && !existsSync(library)) {
  throw new Error(`required staged UniFFI library is missing: ${library}`)
}

test(
  "embedded host supplies the private socket to the Rust SDK",
  { skip: process.platform === "win32" || !existsSync(library), timeout: 10_000 },
  async () => {
    const directory = mkdtempSync(path.join(os.tmpdir(), "cua-driver-embedded-sdk-"))
    const binaryPath = path.join(directory, "fake cua-driver")
    writeFileSync(
      binaryPath,
      `#!/usr/bin/env node
const net = require("node:net");
const fs = require("node:fs");
const args = process.argv.slice(2);
const socketPath = args[args.indexOf("--socket") + 1];
const hostBundleId = args[args.indexOf("--host-bundle-id") + 1];
const server = net.createServer(socket => {
  let buffer = "";
  socket.setEncoding("utf8");
  socket.on("data", chunk => {
    buffer += chunk;
    if (!buffer.includes("\\n")) return;
    const request = JSON.parse(buffer.split("\\n", 1)[0]);
    buffer = buffer.slice(buffer.indexOf("\\n") + 1);
    const result = request.method === "metadata" ? {
      driver_version: "0.10.0",
      contract_version: "0.12.0",
      tools_list_schema_version: "1",
      capability_version: "1",
      mcp_protocol_version: "2025-06-18",
      pid: process.pid,
      embedded: true,
      host_bundle_id: hostBundleId,
    } : { tools: [{ name: "embedded_fixture" }] };
    socket.write(JSON.stringify({ ok: true, result }) + "\\n");
  });
});
server.listen(socketPath, () => fs.chmodSync(socketPath, 0o600));
process.stdin.resume();
process.stdin.on("end", () => server.close(() => process.exit(0)));
`,
    )
    chmodSync(binaryPath, 0o755)

    const { EmbeddedCuaDriverHost } = await import("@trycua/cua-driver/embedded")
    const embedded = new EmbeddedCuaDriverHost(binaryPath, "com.example.t3")

    try {
      const connection = await embedded.start()
      const sdk = await import("@trycua/cua-driver")
      const driver = sdk.CuaDriver.connect(connection.socketPath)
      assert.equal(driver.socketPath(), connection.socketPath)
      assert.deepEqual(JSON.parse(await driver.listToolsJson()), {
        tools: [{ name: "embedded_fixture" }],
      })
      driver.uniffiDestroy()
    } finally {
      await embedded.stop()
      rmSync(directory, { recursive: true, force: true })
    }
  },
)

test(
  "generated Node SDK bindings call the Rust daemon interface",
  { skip: process.platform === "win32" || !existsSync(library), timeout: 10_000 },
  async () => {
    const directory = mkdtempSync(path.join(os.tmpdir(), "cua-driver-node-ffi-"))
    const socketPath = path.join(directory, "driver.sock")
    const fixture = spawn(
      process.execPath,
      [path.join(testDirectory, "native-daemon-fixture.mjs"), socketPath],
      { stdio: ["ignore", "inherit", "inherit", "ipc"] },
    )
    const readyPromise = new Promise((resolve, reject) => {
      fixture.on("error", reject)
      fixture.on("message", (message) => {
        if (message.ready) resolve(null)
      })
    })
    const requests = []
    const requestsPromise = readyPromise.then(
      () =>
        new Promise((resolve, reject) => {
          fixture.on("error", reject)
          fixture.on("message", (message) => {
            if (message.request) requests.push(message.request)
            if (requests.length === 12) resolve(requests)
          })
        }),
    )

    try {
      await readyPromise
      assert.equal(existsSync(socketPath), true)
      const sdk = await import("@trycua/cua-driver")
      const {
        ActionEffect,
        ActionRoute,
        ActionTarget,
        ClickPosition,
        InputDeliveryMode,
        ClickButton,
        ClickInput,
        CuaDriver,
        GetDesktopStateInput,
        ParseVisualRegionsInput,
        ParseVisualRegionsOptions,
      } = sdk
      assert.equal("StdioMcpTransport" in sdk, false)
      await assert.rejects(
        import("@trycua/cua-driver/sdk"),
        error => error?.code === "ERR_PACKAGE_PATH_NOT_EXPORTED",
      )
      await assert.rejects(
        import("@trycua/cua-driver/native"),
        error => error?.code === "ERR_PACKAGE_PATH_NOT_EXPORTED",
      )
      const driver = CuaDriver.connect(socketPath)
      const expectedMethods = [
        "startSession",
        "getSession",
        "listSessions",
        "endSession",
        "getDesktopState",
        "listApps",
        "listWindows",
        "getWindowState",
        "setAgentCursor",
        "getAgentCursorState",
        "click",
        "hover",
        "drag",
        "scroll",
        "typeText",
        "pressKey",
        "parseVisualRegions",
      ]
      assert.equal(
        expectedMethods.every((name) => typeof driver[name] === "function"),
        true,
      )
      const desktopResult = await driver.getDesktopState(
        GetDesktopStateInput.new({ session: "node-run", maxImageDimension: 1600 }),
      )
      const actionResult = await driver.click(
        ClickInput.new({
          position: new ClickPosition.Coordinates({ x: 12, y: 34 }),
          target: new ActionTarget.Desktop({ displayId: "primary" }),
          deliveryMode: InputDeliveryMode.Foreground,
          session: "node-run",
          button: ClickButton.Left,
          count: 1,
        }),
      )
      const apps = await driver.listApps(sdk.ListAppsInput.new({}))
      assert.equal(apps.apps[0].name, "Editor")
      const windows = await driver.listWindows(sdk.ListWindowsInput.new({ pid: 42, onScreenOnly: true }))
      assert.equal(windows.windows[0].windowId, 123n)
      assert.equal(windows.windows[0].zIndex, undefined)
      const state = await driver.getWindowState(sdk.GetWindowStateInput.new({
        pid: 42, windowId: 123n, session: "node-run", query: "Save",
        includeScreenshot: true, includeAccessibilityTree: true,
        maxElements: 10, maxDepth: 3, maxImageDimension: 1600,
      }))
      assert.equal(state.snapshotId, "snapshot-1")
      assert.equal(state.elements[0].label, "Save")
      assert.equal(state.images[0].mimeType, "image/png")
      assert.equal(state.images[0].dataBase64, "cG5n")
      const tokenClick = (token, windowId) => ClickInput.new({
        target: new ActionTarget.Window({ pid: 42, windowId }),
        position: new ClickPosition.Element({ elementToken: token }),
        deliveryMode: InputDeliveryMode.Background, session: "node-run",
      })
      const freshAction = await driver.click(tokenClick(state.elements[0].elementToken, 123n))
      assert.equal(freshAction.effect, ActionEffect.Unverifiable)
      // Service fixtures qualify SDK error propagation, not native token validation.
      for (const [token, windowId, code] of [
        ["stale-token", 123n, "stale_element_token"],
        ["fresh-token", 124n, "element_target_mismatch"],
      ]) {
        await assert.rejects(driver.click(tokenClick(token, windowId)), error => {
          assert.equal(sdk.DriverError.Tool.instanceOf(error), true)
          assert.equal(error.inner.tool, "click")
          assert.equal(error.inner.errorCode, code)
          return true
        })
      }
      const visualResult = await driver.parseVisualRegions(
        ParseVisualRegionsInput.new({
          captureId: "capture-123",
          options: ParseVisualRegionsOptions.new({}),
        }),
      )
      // A pixel click bound to a capture must reach the daemon with its capture_id.
      const capturedAction = await driver.click(
        ClickInput.new({
          position: new ClickPosition.CapturedCoordinates({ x: 56, y: 78, captureId: "capture-123" }),
          target: new ActionTarget.Desktop({ displayId: "primary" }),
          deliveryMode: InputDeliveryMode.Foreground,
        }),
      )
      const tabs = await driver.browserWindowTabs(42, 123n)
      assert.equal(tabs.family, sdk.BrowserEngineFamily.Chromium)
      assert.equal(tabs.status, sdk.BrowserTabsStatus.Available)
      assert.equal(tabs.page.host, "example.org")
      const selected = await driver.selectBrowserTab(42, 123n, tabs.tabs[0].tabRef)
      assert.equal(selected.tabRef, "native-tab")
      assert.equal(selected.windowId, 123n)
      await requestsPromise
      driver.uniffiDestroy()

      assert.equal(desktopResult.text, "node ffi")
      assert.equal(desktopResult.images[0].mimeType, "image/png")
      assert.equal(desktopResult.action, undefined)
      assert.equal(JSON.parse(desktopResult.structuredJson).screenshot_width, 2)
      assert.equal(actionResult.effect, ActionEffect.Unverifiable)
      assert.equal(actionResult.route, ActionRoute.GlobalInput)
      assert.equal(JSON.parse(visualResult.structuredJson).schema, "cua.visual_regions_v1")
      assert.equal("verified" in actionResult, false)
      assert.deepEqual(requests[2].args, {})
      assert.deepEqual(requests[3].args, { pid: 42, on_screen_only: true })
      assert.deepEqual(requests[4].args, {
        pid: 42, window_id: 123, session: "node-run", query: "Save",
        include_screenshot: true, include_accessibility_tree: true,
        max_elements: 10, max_depth: 3, max_image_dimension: 1600,
        full_output: true,
      })
      assert.deepEqual(requests[5].args, {
        target: { kind: "window", pid: 42, window_id: 123 },
        element_token: "fresh-token", delivery_mode: "background", session: "node-run",
      })
      assert.equal(requests[6].args.element_token, "stale-token")
      assert.equal(requests[7].args.target.window_id, 124)
      assert.equal(requests[8].name, "parse_visual_regions")
      assert.deepEqual(requests[8].args, {
        capture_id: "capture-123",
        options: {},
      })
      assert.equal(capturedAction.effect, ActionEffect.Unverifiable)
      assert.equal(requests[9].name, "click")
      assert.deepEqual(requests[9].args, {
        x: 56,
        y: 78,
        capture_id: "capture-123",
        target: { kind: "desktop", display_id: "primary" },
        delivery_mode: "foreground",
      })
      assert.equal(requests[10].name, "browser_window_tabs")
      assert.deepEqual(requests[10].args, { pid: 42, window_id: 123 })
      assert.equal(requests[11].name, "select_browser_tab")
      assert.deepEqual(requests[11].args, { pid: 42, window_id: 123, tab_ref: "native-tab" })
      assert.equal(requests[0].name, "get_desktop_state")
      assert.deepEqual(requests[0].args, { session: "node-run", max_image_dimension: 1600 })
      assert.equal(requests[0].client_kind, "typescript_sdk")
      assert.equal(requests[1].name, "click")
      assert.deepEqual(requests[1].args, {
        x: 12,
        y: 34,
        target: { kind: "desktop", display_id: "primary" },
        delivery_mode: "foreground",
        session: "node-run",
        button: "left",
        count: 1,
      })
    } finally {
      fixture.kill()
      rmSync(directory, { recursive: true, force: true })
    }
  },
)

test(
  "generated Node SDK can own the runtime in process",
  { skip: !existsSync(library), timeout: 10_000 },
  async () => {
    const { CuaDriver, DriverExecutionMode } = await import("@trycua/cua-driver")
    const driver = CuaDriver.create({ embedded: true })
    try {
      assert.equal(driver.executionMode(), DriverExecutionMode.Embedded)
      assert.equal(driver.socketPath(), "")
      assert.equal(driver.isAvailable(), true)
      const metadata = await driver.metadata()
      assert.equal(metadata.embedded, true)
      assert.equal(metadata.pid, process.pid)
      await driver.shutdown()
      assert.equal(driver.isAvailable(), false)
    } finally {
      driver.uniffiDestroy()
    }
  },
)

test(
  "embedded exclusion and lock surface",
  { skip: !existsSync(library), timeout: 10_000 },
  async () => {
    const sdk = await import("@trycua/cua-driver")
    assert.deepEqual(sdk.CaptureFilter.new({}).includeWindowIds, [])
    assert.equal(sdk.CaptureFilter.new({}).includeMenuBar, false)
    const driver = sdk.CuaDriver.create({ embedded: true })
    try {
      await driver.setPolicy(JSON.stringify({
        rules: [{ tool: "*", decision: "allow" }],
        excluded_apps: { password_managers: true },
      }))
      const gate = await driver.daemonStatus()
      assert.equal(gate.permissionsPending, false)
      assert.equal(gate.grantCount, 0n)
      const defaults = await driver.defaultApps()
      assert.ok(Object.hasOwn(defaults, "browser"))
      if (defaults.browser) {
        assert.ok(defaults.browser.identifier)
        assert.ok(Object.values(sdk.PreferredAppSource).includes(defaults.browser.source))
      }
      const status = await driver.screenLock()
      assert.equal(status.screenLocked, status.state === sdk.ScreenLockState.Locked)
      const context = await driver.activeContext()
      assert.equal(typeof context.excluded, "boolean")
      if (context.excluded || context.screenLocked) {
        assert.equal(context.windowTitle, undefined)
        assert.equal(context.urlOrDocument, undefined)
      }
    } finally {
      await driver.shutdown()
    }
  },
)

test(
  "a timed permission UI approval is scoped to the current policy",
  { skip: !existsSync(library), timeout: 10_000 },
  async () => {
    const { CuaDriver, AskReply } = await import("@trycua/cua-driver")
    const prompts = []
    const driver = CuaDriver.createWithPermissionUi({
      async showPrompt(request) {
        prompts.push(request.tool)
        if (prompts.length > 1) throw new Error("prompt dismissed")
        return new AskReply.AllowFor({ ttlMs: 30_000n })
      },
    })
    try {
      const policy = JSON.stringify({ rules: [{ tool: "health_report", decision: "ask" }] })
      await driver.setPolicy(policy)
      for (let i = 0; i < 2; i++) {
        assert.equal((await driver.callTool("health_report", "{}")).isError, false)
      }
      assert.deepEqual(prompts, ["health_report"])
      assert.equal((await driver.daemonStatus()).grantCount, 1n)
      await driver.setPolicy(policy)
      assert.equal((await driver.daemonStatus()).grantCount, 0n)
      assert.equal((await driver.callTool("health_report", "{}")).errorCode, "authorization_required")
      assert.equal((await driver.daemonStatus()).grantCount, 0n)
    } finally {
      await driver.shutdown()
      driver.uniffiDestroy()
    }
  },
)
