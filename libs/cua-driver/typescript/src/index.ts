/**
 * Rust-backed SDK for Cua Driver client applications.
 *
 * Agents should configure `cua-driver mcp` through their runtime's existing
 * MCP client instead of importing a language MCP facade.
 */
import {
  CuaDriver as NativeCuaDriver,
  type CuaDriverLike,
  type PermissionUi,
  type DriverOptions,
  SdkClientKind,
} from "./native/cua_driver_sdk.js"
import { createDriver } from "./daemon.js"

/**
 * Options for `CuaDriver.create()`. `embedded: true` forces the in-process
 * runtime on macOS, where `create()` otherwise prefers the CuaDriver.app
 * daemon so the agent cursor overlay and the app's permissions work.
 */
export type CreateOptions = Partial<DriverOptions> & { embedded?: boolean }

// Constructors return native clients with live permission controls. Keep
// the released structural interface usable by existing client adapters.
type NativeConstructors = {
  [K in keyof typeof NativeCuaDriver]: (typeof NativeCuaDriver)[K] extends
    (...args: infer A) => CuaDriverLike ? (...args: A) => NativeCuaDriver : (typeof NativeCuaDriver)[K]
}
const CuaDriver = NativeCuaDriver as {
  create(options?: CreateOptions): NativeCuaDriver
  connect(socketPath?: string): NativeCuaDriver
} & NativeConstructors & typeof NativeCuaDriver
export type PermissionUI = PermissionUi
type CuaDriver = NativeCuaDriver

// The same native library backs Python and TypeScript. The package root tags
// both the canonical same-process constructor and the temporary daemon
// compatibility constructor with the importing runtime.
NativeCuaDriver.create = (options?: CreateOptions) => {
  const { embedded = false, claudeCodeCompatibility = false } = options ?? {}
  return createDriver(
    () => NativeCuaDriver.connectWithClientKind(undefined, SdkClientKind.Typescript),
    () =>
      NativeCuaDriver.createWithClientKind({ claudeCodeCompatibility }, SdkClientKind.Typescript),
    embedded,
    claudeCodeCompatibility,
  )
}
NativeCuaDriver.createConfigured = (options) =>
  NativeCuaDriver.createConfiguredWithClientKind(options, SdkClientKind.Typescript)
NativeCuaDriver.createConfiguredWithAuthorizationHost = (options, host) =>
  NativeCuaDriver.createConfiguredWithAuthorizationHostAndClientKind(
    options,
    host,
    SdkClientKind.Typescript,
  )
NativeCuaDriver.createConfiguredWithActivityObserver = (options, observer) =>
  NativeCuaDriver.createConfiguredWithActivityObserverAndClientKind(
    options,
    observer,
    SdkClientKind.Typescript,
  )
NativeCuaDriver.createConfiguredWithHostIntegrations = (options, host, observer) =>
  NativeCuaDriver.createConfiguredWithHostIntegrationsAndClientKind(
    options,
    host,
    observer,
    SdkClientKind.Typescript,
  )
NativeCuaDriver.createPrivateWorker = (options) =>
  NativeCuaDriver.createPrivateWorkerWithClientKind(options, SdkClientKind.Typescript)
NativeCuaDriver.connect = (socketPath?: string) =>
  NativeCuaDriver.connectWithClientKind(socketPath, SdkClientKind.Typescript)

export * from "./native/index.js"
export { CuaDriver }
export { default } from "./native/index.js"
