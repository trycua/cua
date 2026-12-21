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

## App selection and screenshots

The default packed MCP surface lists visible apps with `apps({})`. A record
includes the PID, the front window's `window_id` and, for an app with several
windows, `window_ids`. When stacking order is unknown, `window_id` can be
`null`. Select an app with `apps({select: pid})`. In an authorized
`--foreground` session, `focus: true` also brings the selected or launched
window to the front. Selection alone leaves focus unchanged.

The next `computer({})` returns a window image and numbered controls.
To limit transfer size, use
`computer({format: "jpeg", quality: 75, max_width: 800})`. PNG is the
default. JPEG quality ranges from 1 to 95 and defaults to 85. The driver
fits the image within the requested pixel limit on both axes, preserving
the aspect ratio. The default limit is 1024. Use coordinates in the
returned image. A new limit on an action call applies to the next image.
The driver checks the lossless frame before dispatching pixel input.

## Experimental desktop and browser scripts

Run `cua-driver mcp --codemode` to opt in. It exposes `computer` and, when
policy permits, a separate `browser_download` confirmation. The script tool
requires an enabled `run_script` and a compatible daemon or `--direct`.
The host chooses delivery. `--foreground` permits activation, pointer
movement and screen crops. A background session refuses `w.focus()`.

Send `computer({})` to list open apps. In a script, `cua.apps()` returns
the same records. Browser records include their engine, product, CDP
capability and a hint from the visible window title. Discovery neither
opens a debugger connection nor reads private tabs. For an existing window
whose `browser.cdp` is `"attach"`, pass the PID and window ID to a script
like this one.

```js
const w = cua.window({pid: 1234, window_id: 42}).attach()
return w.tabs()
```

Attachment requires the driver's normal host authorization. A browser
can support CDP and still refuse attachment. The selected tab persists
on `cua.window()`. If several tabs are candidates, choose one with
`w.tab(id)` from `w.tabs()`. This leaves the user's active tab alone.
Page actions use DOM refs or locators and revalidate their targets before
mutation. Use `{native: true, name: "…"}` for browser chrome. A page
screenshot cannot authorize native pixel input.

For native input, set a field or choose a combo box option directly with
`w.set(row, value)`. Include the returned `view` beside `script` when
using native rows or pixels from a previous reply. A script can also
obtain fresh rows and use them in the same call.

```js
const w = cua.window(1234)
const fields = w.query({name: "Search"})
if (fields.length === 1 && fields[0].row != null) w.set(fields[0].row, "Berlin")
```

The last window supplies an updated view. A new dialog or a sole surviving
parent can become the observed window. The old handle stays pinned.
Inspect the returned `window_id` and resume with `cua.window()` and the
new view in the next call. Ambiguous changes require explicit selection.
Named controls are resolved at dispatch. A changed row or pixel frame stops
input. Check earlier effects before repeating an operation.

Page views and ordinary field edits usually need only text. Native
inspection and visual actions include a screenshot. Request one with
`w.snapshot({image: true})`, or use `image: false` for a tree alone.
`w.snapshot({native: true, tree: false, format: "jpeg", quality: 75,
max_width: 800})` returns only a native image. `cua.desktop()` accepts
the same encoding and size options. Only a window image can supply
coordinates for native input.

Calls finish in order with or without `await`. The tool description uses
[the runtime declaration](../rust/crates/cua-driver/src/live/code/contract.d.ts).
Rust erases type annotations and checks syntax, known receivers, literal
option names and arity before execution. Computed values are checked at
each call. The QuickJS limits apply, with a 16 KiB script and a nesting
and complexity limit.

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
