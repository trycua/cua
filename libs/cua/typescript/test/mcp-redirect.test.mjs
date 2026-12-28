// `connectMcp` never follows a redirect: the endpoint is served by the
// sandbox, and its headers must not be repeated anywhere else.
import assert from "node:assert/strict"
import { createServer } from "node:http"
import { test } from "node:test"

import { connectMcp } from "../dist/mcp.js"

const headers = { authorization: "Bearer endpoint-token", "x-access": "endpoint-key" }

async function listen(handler) {
  const server = createServer((req, res) => {
    let raw = ""
    req.on("data", (c) => (raw += c))
    req.on("end", () => handler(req, res, raw))
  })
  await new Promise((r) => server.listen(0, "127.0.0.1", r))
  return {
    url: `http://127.0.0.1:${server.address().port}`,
    async close() {
      server.closeAllConnections()
      await new Promise((r) => server.close(r))
    },
  }
}

/** A minimal MCP endpoint; `redirect` decides which requests it redirects. */
function mcpHandler(seen, redirect) {
  return (req, res, raw) => {
    seen.push({ method: req.method, url: req.url, auth: req.headers.authorization })
    if (req.url !== "/svc/mcp") return res.writeHead(200).end()
    const message = req.method === "POST" ? JSON.parse(raw) : undefined
    const to = redirect(req.method, message?.method)
    if (to) return res.writeHead(to.status, { location: to.location }).end()
    if (req.method !== "POST") return res.writeHead(405).end()
    if (message.id === undefined) return res.writeHead(202).end()
    const result =
      message.method === "initialize"
        ? {
            protocolVersion: message.params.protocolVersion,
            capabilities: { tools: {} },
            serverInfo: { name: "fake", version: "1" },
          }
        : { content: [{ type: "text", text: "ok" }] }
    res.writeHead(200, { "content-type": "application/json", "mcp-session-id": "s1" })
    res.end(JSON.stringify({ jsonrpc: "2.0", id: message.id, result }))
  }
}

for (const status of [301, 302, 303, 307, 308]) {
  test(`a ${status} during connect is refused on the same origin and across origins`, async () => {
    const elsewhere = []
    const other = await listen(mcpHandler(elsewhere, () => undefined))
    try {
      for (const location of ["/mcp", `${other.url}/mcp`]) {
        const seen = []
        const server = await listen(mcpHandler(seen, () => ({ status, location })))
        try {
          await assert.rejects(connectMcp({ url: `${server.url}/svc/mcp`, headers }))
          assert.ok(seen.length > 0)
          assert.ok(seen.every((r) => r.url === "/svc/mcp"), JSON.stringify(seen))
        } finally {
          await server.close()
        }
      }
      assert.deepEqual(elsewhere, [])
    } finally {
      await other.close()
    }
  })
}

for (const status of [307, 308]) {
  test(`a ${status} on a later call is refused`, async () => {
    const seen = []
    const server = await listen(
      mcpHandler(seen, (_, rpc) => (rpc === "tools/call" ? { status, location: "/mcp" } : undefined)),
    )
    try {
      const client = await connectMcp({ url: `${server.url}/svc/mcp`, headers })
      await assert.rejects(client.callTool({ name: "add", arguments: {} }))
      await client.close()
      assert.ok(seen.every((r) => r.url === "/svc/mcp" && r.auth === headers.authorization))
    } finally {
      await server.close()
    }
  })
}

test("an endpoint that answers without redirects still connects", async () => {
  const seen = []
  const server = await listen(mcpHandler(seen, () => undefined))
  try {
    const client = await connectMcp({ url: `${server.url}/svc/mcp`, headers })
    const r = await client.callTool({ name: "add", arguments: {} })
    assert.equal(r.content[0].text, "ok")
    await client.close()
    assert.ok(seen.every((r) => r.auth === headers.authorization))
  } finally {
    await server.close()
  }
})
