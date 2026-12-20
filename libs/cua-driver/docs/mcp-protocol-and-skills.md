# MCP protocol and skills

The Rust `cua-driver mcp` endpoint supports modern MCP `2026-07-28` over stdio
and retains the legacy `initialize` flow with version `2025-06-18`. Direct and
daemon-backed stdio use the same protocol and skill catalog.

This implementation shipped in Cua Driver 0.28.0 through PR #3609. MCP uses
date-based protocol revisions: `2026-07-28` is the modern revision implemented
here. The JSON-RPC `2.0` envelope and MCP SDK 2.x package versions are separate
version numbers, so “MCP 2.0” is not a precise protocol revision name.

## Connect

Keep the existing MCP server command:

```json
{
  "command": "cua-driver",
  "args": ["mcp"]
}
```

A modern client sends protocol metadata on every request. Discovery does not
require initialization:

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "method": "server/discover",
  "params": {
    "_meta": {
      "io.modelcontextprotocol/protocolVersion": "2026-07-28",
      "io.modelcontextprotocol/clientCapabilities": {}
    }
  }
}
```

The response reports the supported modern version, tools, resources, and the
`io.modelcontextprotocol/skills` extension. Every modern result includes
`resultType: "complete"`. Discovery, list, read, and `skills/get` responses
include conservative cache hints: `ttlMs: 0` and `cacheScope: "private"`. Capabilities are per request; successful discovery does not excuse
missing metadata on subsequent requests.

Legacy clients negotiate `2025-06-18` through
`initialize.params.protocolVersion`, then make metadata-free requests. The
namespaced `io.modelcontextprotocol/protocolVersion` key is modern-only; using
it with `2025-06-18` is rejected as an unsupported per-request version.
Protocol metadata never grants desktop permissions, changes the runtime mode,
or transfers another connection's session ownership. Repeat explicit Driver
session names on calls as usual. When a response is lost, verify state before
retrying an action.

## Read the bundled skill

Use `skills/list` to discover the catalog. Use `skills/get` with
`uri: "skill://cua-driver/SKILL.md"` to retrieve the skill entry, including its
full frontmatter and resource manifest. The entry lists every bundled file,
with a `sha256:` digest and byte size.

Use `resources/read` to fetch a listed URI. For example, a modern request is:

```json
{
  "jsonrpc": "2.0",
  "id": 2,
  "method": "resources/read",
  "params": {
    "uri": "skill://cua-driver/SKILL.md",
    "_meta": {
      "io.modelcontextprotocol/protocolVersion": "2026-07-28",
      "io.modelcontextprotocol/clientCapabilities": {
        "extensions": { "io.modelcontextprotocol/skills": {} }
      }
    }
  }
}
```

The eight-file pack includes the main skill, README, platform guides, browser
guide, recording guide, and embedding guide. It is embedded in the endpoint
binary, so serving it needs no separate skill installation. Only those exact
resource URIs are readable. Directory listing, archives, arbitrary local
files, and script execution are not supported by this endpoint.

Clients verify each resource's raw UTF-8 bytes against the manifest before
using it. Reading a resource does not activate a skill. The host owns skill
selection, content-bound consent, and any execution approval. A base MCP client
may support tools and resource reads without supporting native skill loading.

## Verified client behavior

A clean macOS VM test with the released Cua Driver 0.28.0 established these
client boundaries:

- Codex 0.154.0 discovered and read the embedded skill through its MCP resource
  APIs with the filesystem skill link absent, then used the Driver tools.
- Claude Code 2.1.268 listed and read the embedded resources explicitly with
  the filesystem skill link absent. It did not include the remote skill in its
  native startup skill catalog, so filesystem installation remains the native
  activation path for that client version.

Both clients completed a background Calculator action while another app stayed
active. Those runs verify client interoperability and resource access. They do
not change the host-owned activation, consent, or action-approval boundaries.

Modern `skills/list` and `skills/get` results conform to `ListSkillsResult`
and `GetSkillResult` in the
[Skills extension schema](https://github.com/modelcontextprotocol/ext-skills/blob/c040fe23ec084fbb540390f994a50c8c75e72f7b/schema/beta/schema.json)
at `c040fe23ec084fbb540390f994a50c8c75e72f7b`. Both require `resultType`,
`ttlMs`, and `cacheScope`. Legacy `2025-06-18` results carry none of these
fields, and the skill entry, manifest, and digests are identical in both
protocols.

## HTTP limitation

The authenticated loopback HTTP endpoint remains on legacy MCP. It explicitly
rejects modern metadata and discovery requests. Use stdio for `2026-07-28`.
Modern HTTP requires a reviewed application-handle contract so sessions can
survive connection changes without weakening client isolation. OAuth and
gateway ownership remain in RFC #3197.

## Reproduce the protocol check

From the repository root, install the isolated test dependencies and point the
probe at the source-built candidate:

```sh
npm ci --ignore-scripts --prefix .github/scripts/cua-driver-mcp-compat/modern-client
CUA_DRIVER_BINARY=/absolute/path/to/cua-driver \
  node .github/scripts/cua-driver-mcp-compat/verify-modern.mjs
```

The probe uses `@modelcontextprotocol/client` 2.0.0 with the modern version
pinned. It verifies discovery, a read-only tool call, skill enumeration and
retrieval, complete resource bytes and hashes, and invalid-request rejection.
It uses isolated state and makes no model or account calls. CI runs this probe
on Linux, macOS, and Windows. This proves server/SDK interoperability, not
native skill activation in a particular host.

## Experimental script tool

Start `cua-driver mcp --codemode` for a `computer` script tool and a separate
`browser_download` confirmation when policy permits downloads. The default
packed surface, `--legacy-mcp`, `--pid`, and the SDK keep their existing
interfaces. The script tool requires an enabled `run_script` and a compatible
daemon or `--direct`. Use `--foreground` only when the host permits activation,
pointer movement and screen crops. A background session refuses `win.focus()`.

Send `{}` to list apps. In the next call, send a JavaScript function body
in `script`. For example, given a PID from the app list, use

```js
const w = cua.window(1234)
const fields = w.query({ role: "textbox", name: "Search" })
if (fields.length === 1) w.type("Berlin", fields[0].row, { replace: true })
return fields.length
```

Calls finish in order, with or without `await`. The tool description uses
[the runtime declaration](../rust/crates/cua-driver/src/live/code/contract.d.ts).
Rust erases type annotations and checks syntax, known receivers, literal
option names and arity before execution. Computed values are checked at each
call. A runtime exception can follow successful input. Inspect the latest
state before repeating a step. The QuickJS limits apply, with a 16 KiB
script and a nesting/complexity limit.

The last window supplies a fresh image and tree. Use
`w.snapshot({ image: false })` for just the tree or
`w.snapshot({ tree: false, screenshot_format: "png" })` for just the image.
JPEG is the default. For a native row or window-relative pixel from a reply,
include its top-level `view` number beside `script` on the next call, or
take a fresh snapshot in that script. Named controls are resolved again at
dispatch. Switching windows invalidates the input view.

For web content, call `w.attach()` on a browser window. Attachment uses
the driver's normal authorization and can refuse setup. A grant must come
from the host. Use `w.tabs()` and `w.tab(id)` to select a specific tab
without bringing it forward. Page refs and locators use the bound browser
tools. After attachment, use `{ native: true, name: "…" }` for browser
chrome and `w.snapshot({ native: true })` for window pixels. A page
screenshot cannot authorize native pixel input. DOM keys target editable
controls.

For a separate driver-owned profile, use the returned handle from
`const page = w.attach({ profile: { mode: "isolated_new" } })`. This
requires `--foreground` and a verified system browser. The original
window stays separate. An `isolated_named` profile also takes a `name`
and persists after the session.

End a script with `return w.download(ref, { destinationRoot })` to prepare
one download. This leaves the file untouched. Submit the returned request
to the destructive `browser_download` tool for host approval, with the
absolute destination directory. The request belongs to this connection
and expires on the next script or download attempt. The driver checks the
page ref again before clicking.
