import assert from "node:assert/strict"
import { existsSync } from "node:fs"
import path from "node:path"
import { test } from "node:test"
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

test(
  "embedded subpath is the same generated Rust host as the SDK root",
  { skip: !existsSync(library) },
  async () => {
    const root = await import("@trycua/cua-driver")
    const embedded = await import("@trycua/cua-driver/embedded")

    assert.equal(embedded.EmbeddedCuaDriverHost, root.EmbeddedCuaDriverHost)
    assert.equal(embedded.EmbeddedDriverHostOptions, root.EmbeddedDriverHostOptions)
    assert.equal(embedded.EmbeddedPermissionMode, root.EmbeddedPermissionMode)

    const requiredOptions = {
      binaryPath: "/example/cua-driver",
      hostBundleId: "com.example.host",
      dangerouslyBypassApprovals: false,
      environment: [],
      inheritStderr: false,
    }
    assert.equal(
      embedded.EmbeddedDriverHostOptions.new(requiredOptions).noOverlay,
      false,
    )

    assert.throws(
      () => new embedded.EmbeddedCuaDriverHost("", "com.example.host"),
      error => error?.inner?.reason === "binary_path must not be empty",
    )

    assert.throws(
      () =>
        embedded.EmbeddedCuaDriverHost.withOptions(
          embedded.EmbeddedDriverHostOptions.new({
            binaryPath: "/example/cua-driver",
            hostBundleId: "com.example.host",
            dangerouslyBypassApprovals: false,
            environment: [
              embedded.EmbeddedEnvironmentVariable.new({
                name: "CUA_DRIVER_PERMISSION_MODE",
                value: "unrestricted",
              }),
            ],
            inheritStderr: false,
          }),
        ),
      error => error?.inner?.reason?.includes("safe allowlist") === true,
    )
  },
)

test(
  "optional permission callbacks support live revocation through the native SDK",
  { skip: !existsSync(library), timeout: 15_000 },
  async () => {
    const { CuaDriver, AskReply, PolicyDecision } = await import("@trycua/cua-driver")
    const asked = []
    const onboarded = []
    const ui = {
      async showPrompt(request) {
        asked.push(request.tool)
        return AskReply.AllowOnce.new()
      },
      async showOnboarding(status) {
        onboarded.push(status.pid)
      },
    }
    const driver = CuaDriver.createWithPermissionUi(ui)
    try {
      const status = await driver.daemonStatus()
      assert.equal(status.pid, process.pid)
      assert.deepEqual(onboarded, [])
      await driver.showOnboardingIfNeeded(ui)
      assert.deepEqual(onboarded, status.permissionsPending ? [process.pid] : [])
      await driver.setPolicy({ rules: [{ tool: "get_config", decision: PolicyDecision.Ask }] })
      for (let i = 0; i < 2; ++i) {
        const result = await driver.callTool("get_config", "{}")
        assert.equal(result.isError, false, result.text)
      }
      assert.deepEqual(asked, ["get_config", "get_config"])
      await driver.setPolicy({ rules: [] })
      const denied = await driver.callTool("get_config", "{}")
      assert.equal(denied.errorCode, "permission_denied")
    } finally {
      await driver.shutdown()
      driver.uniffiDestroy()
    }
  },
)

test(
  "legacy authorization hosts answer live asks with the original digest contract",
  { skip: !existsSync(library), timeout: 15_000 },
  async () => {
    const {
      CuaDriver, DriverAuthorizationAction, PolicyDecision, SessionPermissionMode,
    } = await import("@trycua/cua-driver")
    const seen = []
    const driver = CuaDriver.createConfiguredWithAuthorizationHost({
      authorization: {
        allowedModes: [SessionPermissionMode.Standard],
        compatibilityMode: SessionPermissionMode.Standard,
        unrestrictedAcknowledged: false,
        maxSessionTtlSeconds: 60n,
        maxIdleTtlSeconds: 30n,
      },
    }, {
      async authorize(request) {
        seen.push(request)
        return { action: DriverAuthorizationAction.Allow, requestDigest: request.requestDigest }
      },
    })
    try {
      await driver.setPolicy({ rules: [{ tool: "get_config", decision: PolicyDecision.Ask }] })
      for (let i = 0; i < 2; ++i) {
        const result = await driver.callTool("get_config", "{}")
        assert.equal(result.isError, false, result.text)
      }
      assert.equal(seen.length, 1)
      assert.equal(seen[0].adapterId, "get_config")
      assert.equal(seen[0].schema, "cua-driver-authorization-request-v1")
    } finally {
      await driver.shutdown()
      driver.uniffiDestroy()
    }
  },
)
