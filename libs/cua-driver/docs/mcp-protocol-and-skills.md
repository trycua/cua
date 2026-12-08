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
`resultType: "complete"`. Discovery and list/read responses include conservative
cache hints. Capabilities are per request; successful discovery does not excuse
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

The Skills extension follows accepted SEP-2640 at
`d6b31a03504c15677d49b922b6b6ace0ef65728d`; its upstream publication is still
pending. In particular, cache metadata for `skills/get` is unresolved upstream,
so Driver does not add cache hints to that method.

## Tool list profiles

A model re-reads every listed tool schema on every turn, so `tools/list` is
lean by default: the core of the observe, act, batch and browser loop in
compact form, not the whole inventory (about 140 KB, 60 or more tools; the lean list is about 77 KB).

- **Listed by default:** `get_window_state`, `list_windows`, `list_apps`,
  `launch_app`, `zoom`, `get_desktop_state`, `click`, `type_text`, `press_key`,
  `hotkey`, `scroll`, `set_value`, `invoke_menu`, `set_window_frame`,
  `run_steps`, `run_script`, `verify_state`, `check_permissions`, `get_guide`,
  `get_browser_state`, `browser_prepare`, `browser_click`, `browser_type`,
  `browser_pointer`, `browser_navigate` (those the platform registers).
  `double_click`, `right_click`, `drag` and `move_cursor` stay reachable as
  `run_steps` steps.
- **Not listed:** recording and replay, cursor theme/badge/motion, `set_config`,
  session lifecycle, `health_report`, the other browser tools, clipboard and
  the rest. They are named in the result's `hidden_tools` and in the
  `get_guide` description.
- **Advertisement only.** An unlisted tool is still callable by name, and
  `tools/call` authorizes and validates it against the full registry exactly
  as before (policy, session, consent, risk). The SDK, the daemon socket, the
  CLI and the contract manifest keep the full inventory. A client that calls
  only tools it was handed (Claude Code) needs the opt-in below to reach an
  unlisted tool.
- **Lean entries** keep `name`, the whole `description`, `inputSchema`
  (optional advanced properties the server still accepts, such as `target`,
  `ui_tree_revision`, `capture_id`, `debug_image_out` and `post_action_wait`,
  are not advertised) and `annotations`. They omit `outputSchema`,
  `capabilities` and `risk`. Prose is never cut: a first version that cut
  descriptions at a sentence boundary lost the semantics of `drag` results and
  doubled its calls in the benchmark.
- **Opt in:** `tools/list` with `{"profile":"full"}` returns the complete
  list. `CUA_DRIVER_TOOLS=full` in the server's environment makes that the
  default; `CUA_DRIVER_TOOLS=lean,clipboard_write,browser_dialog` (or
  `{"include":[...]}` on the request) adds named tools to the lean list.
  The request wins over the environment.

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
