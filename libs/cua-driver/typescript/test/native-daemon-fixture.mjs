import net from "node:net"

const socketPath = process.argv[2]
if (!socketPath) throw new Error("missing socket path")

let completedCalls = 0
const server = net.createServer((connection) => {
  let buffer = ""
  connection.setEncoding("utf8")
  connection.on("data", (chunk) => {
    buffer += chunk
    const newline = buffer.indexOf("\n")
    if (newline < 0) return
    const request = JSON.parse(buffer.slice(0, newline))
    buffer = buffer.slice(newline + 1)
    if (request.method === "metadata") {
      connection.write(
        `${JSON.stringify({
          ok: true,
          result: {
            driver_version: "0.12.6",
            contract_version: "0.12.0",
            tools_list_schema_version: "1",
            capability_version: "1",
            mcp_protocol_version: "2025-06-18",
            pid: process.pid,
            embedded: false,
            host_bundle_id: null,
          },
        })}\n`,
      )
      return
    }
    process.send?.({ request })
    let structuredContent = {
      effect: "unverifiable",
      route: "global_input",
      delivery: { mode: "not_applicable" },
    }
    let isError = false
    if (request.name === "get_desktop_state") structuredContent = { screenshot_width: 2, screenshot_height: 2 }
    if (request.name === "list_apps") structuredContent = { apps: [{ pid: 42, name: "Editor", running: true, active: false }] }
    if (request.name === "list_windows") structuredContent = { windows: [{ pid: 42, window_id: 123, app_name: "Editor", title: "Document", bounds: { x: 0, y: 0, width: 800, height: 600 }, is_on_screen: true, z_index: null }] }
    if (request.name === "get_window_state") structuredContent = { pid: 42, window_id: 123, snapshot_id: "snapshot-1", screenshot_width: 800, screenshot_height: 600, elements: [{ element_index: 0, role: "button", depth: 0, element_token: "fresh-token", label: "Save" }] }
    if (request.name === "browser_window_tabs") structuredContent = {
      pid: 42, window_id: 123, is_browser: true, product: "helium", family: "chromium",
      status: "available", is_private: false, active_tab_ref: "native-tab",
      tabs: [{ tab_ref: "native-tab", title: "Tab", active: true }],
      page: { title: "Tab", host: "example.org", url: "https://example.org" },
    }
    if (request.name === "select_browser_tab") structuredContent = request.args
    if (request.name === "parse_visual_regions") structuredContent = {
      schema: "cua.visual_regions_v1",
      capture: {
        capture_id: "capture-123",
        source: { kind: "primary_desktop", display_id: "primary" },
        screenshot: { reference: "sha256:abc", width: 2, height: 2, mime_type: "image/png", sha256: "abc" },
        action_coordinate_space: { kind: "identity" },
      },
      parser: { extension_id: "cua-perception", extension_version: "1.0.0", model_id: "fixture", model_version: "1", runtime: "fixture" },
      regions: [],
      timing: { duration_ms: 1 },
    }
    if (request.name === "click" && (request.args.element_token === "stale-token" || request.args.target?.window_id === 124)) {
      isError = true
      structuredContent = { code: request.args.element_token === "stale-token" ? "stale_element_token" : "element_target_mismatch" }
    }
    connection.write(
      `${JSON.stringify({
        ok: true,
        result: {
          content: [
            { type: "text", text: "node ffi" },
            { type: "image", mimeType: "image/png", data: "cG5n" },
          ],
          structuredContent,
          isError,
        },
      })}\n`,
    )
    completedCalls += 1
    if (completedCalls === 12) server.close()
  })
})

server.listen(socketPath, () => process.send?.({ ready: true }))
