/**
 * Rust-backed SDK for Cua Driver client applications.
 *
 * Agents should configure `cua-driver mcp` through their runtime's existing
 * MCP client instead of importing a language MCP facade.
 */
import {
  AskReply,
  CuaDriver as NativeCuaDriver,
  type CuaDriverLike,
  type DriverOptions,
  type DriverActivityObserver,
  type PermissionUi as PermissionUI,
  SdkClientKind,
} from "./native/cua_driver_sdk.js"
import { createDriver } from "./daemon.js"

/**
 * Options for `CuaDriver.create()`. `embedded: true` forces the in-process
 * runtime on macOS, where `create()` otherwise prefers the CuaDriver.app
 * daemon so the agent cursor overlay and the app's permissions work.
 */
export type CreateOptions = Partial<DriverOptions> & { embedded?: boolean }

const CuaDriver = NativeCuaDriver as typeof NativeCuaDriver & {
  create(options?: CreateOptions): CuaDriverLike
  connect(socketPath?: string): CuaDriverLike
  createWithPermissionUi(ui?: PermissionUI, observer?: DriverActivityObserver): CuaDriverLike
}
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
const createWithUI = NativeCuaDriver.createWithPermissionUi.bind(NativeCuaDriver)
NativeCuaDriver.createWithPermissionUi = (ui, observer) =>
  createWithUI(ui && {
    async showPrompt(request, options) {
      try {
        return (await ui.showPrompt(request, options)) === AskReply.Allow ? AskReply.Allow : AskReply.Deny
      } catch {
        return AskReply.Deny
      }
    },
  }, observer, SdkClientKind.Typescript)
NativeCuaDriver.createPrivateWorker = (options) =>
  NativeCuaDriver.createPrivateWorkerWithClientKind(options, SdkClientKind.Typescript)
NativeCuaDriver.connect = (socketPath?: string) =>
  NativeCuaDriver.connectWithClientKind(socketPath, SdkClientKind.Typescript)

export * from "./native/index.js"
export { CuaDriver, type PermissionUI }
export { default } from "./native/index.js"
