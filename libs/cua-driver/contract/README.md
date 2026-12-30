# Experimental cua-driver SDK contract

This directory contains the checked-in, generated portable cua-driver SDK
contract. The Rust crate at
`rust/crates/cua-driver-contract` is the source of truth. It generates this
manifest and exports the request/result records consumed by the live daemon and
the UniFFI SDK. Python and TypeScript bindings are generated from the compiled
Rust library by `scripts/generate-uniffi-bindings.mjs`.

Execution, platform integration, policy, and permission handling remain in
Rust. `CuaDriver.create()` owns that runtime in the importing process;
`connect()` uses an existing daemon through the shared Rust socket client.
Agents independently use the public `cua-driver mcp`
surface through their runtime's existing MCP client.

## Scope and compatibility

The typed slice covers the cross-platform session lifecycle tools:

- `start_session`
- `get_session`
- `list_sessions`
- `end_session`

Ordinary calls do not need `start_session`. The runtime creates one implicit
session for the authenticated transport lease and reuses it until transport
close, explicit end, or five minutes of inactivity. Select the window or
desktop on each action and use `get_session` to inspect session state.

It also covers the portable whole-desktop loop:

- `get_desktop_state` for a screenshot, or just display geometry or pointer
  position with `metadata_only` set to `display` or `pointer`
- `set_window_frame` for exact, read-back-verified top-level window geometry
- `invoke_menu` for an exact native application-menu path resolved live at each hop
- `click` with an exact per-call window or desktop `target`, `count` and `button`
- `hover` to move the pointer over a point without clicking
- `drag` and `scroll` in native desktop coordinates
- `type_text` and `press_key` against the foreground application, including
  shortcuts with `modifiers`
- `clipboard_read` for available types and opt-in plain-text readback
- `clipboard_write` for text, image, and file-URL clipboard content

The typed native-window flow includes `list_apps`, `list_windows`, and
`get_window_state`, with discovery records, snapshot-bound element tokens,
optional accessibility metadata, and screenshot images attached to the typed
snapshot. `click` accepts one `ClickPosition` (coordinates or element token), an
explicit `ActionTarget`, and an explicit `InputDeliveryMode`, and returns
`ActionResult` directly. Native refusals become `DriverError.Tool`.
See the [0.8 SDK contract migration](../docs/native-window-sdk-migration.md)
for the intentional SDK break and unchanged CLI/MCP wire forms.

The optional `default_apps` field in a `list_apps` reply maps each available
category to `{name, identifier, source}`. The identifier is a macOS bundle ID,
a Linux desktop file ID without `.desktop`, or a Windows app ID or executable
basename. The source is `os_default`, `running`, or `installed`. A category
with no permitted choice is omitted. Send `{"defaults_only":true}` to read
just this summary with empty `apps` and `processes` arrays. The existing typed
`list_apps` method still returns the inventory. Use the SDK's `default_apps`
method for the typed summary.

The canonical `browser_window_tabs` tool takes `{"pid":42,"window_id":123}`.
`BrowserWindowTabs` includes `is_browser`, optional `product`, `family`
(`chromium`, `gecko`, `webkit` or `unknown`), `status`, nullable `is_private`,
`tabs`, optional `active_tab_ref` and optional `page`. Only `available` with
`is_private:false` permits tab or page data. Private windows return
`private` and `is_private:true`. Unverified providers return `unknown`, and
other apps return `not_browser`. These last two statuses leave privacy
unknown. A tab contains `tab_ref`, nullable `active` and optional `title`.
The active page may have a sanitized `title`, `host` and HTTP(S) origin
in `url`. A bare address without a scheme can identify a host only.

`select_browser_tab` adds the returned `tab_ref` to the same window target
and returns `BrowserTabSelection` with those three fields on confirmed
selection. References are scoped to a session, process lifetime and
window. Both operations enforce exclusions and the caller's desktop
permissions independently of browser debugging grants.

The native `launch_app` tool accepts `{"urls":["https://example.org/"]}`
without an app. It resolves the OS handler using the same evidence as
`default_apps`. A preference inferred from running or installed apps does
not authorize opening a URL. Excluding the OS browser refuses this launch.
The original launch arguments still pass through policy and confirmation.

On macOS, an element's application-defined actions are published in the optional
`custom_actions` output field as `{name, raw}` records. `name` is the readable
action label; `raw` is the exact action envelope supplied by the application.
Either can be passed as `click.action`. Standard AX actions remain in `actions`.
Windows and Linux do not emit `custom_actions`. This additive element output
does not change `ActionResult` or the RFC #4009 action-outcome contract.

macOS retains groups and scroll areas whose batched attributes contain a title,
description, value, or help. Empty layout containers still collapse before the
action-name request, including containers exposing only actions, so layout-only
nodes do not acquire an additional AX round trip.

The canonical session-owned cursor slice is shared exactly by MCP and both
generated SDKs:

- `set_agent_cursor` to update `enabled` or `badge` on a session
- `get_agent_cursor_state`

Session contracts are marked `canonical_runtime`: the same typed Rust input,
output, and metadata declaration builds the live MCP tool. The preferred action
target is a tagged union: `{kind:"window", pid, window_id}` or
`{kind:"desktop", display_id:"primary"}`. The SDK uses `target`. Native MCP
calls may also address a window with `pid` and `window_id` or the desktop
with `scope: "desktop"`. Do not mix those fields with `target`. Desktop
contracts are marked `portable_subset` because their typed Rust inputs
project a subset of the richer platform schemas. Successful
SDK-path structured payloads are validated against the shared Rust output
types in the live registry.

The platform schemas remain richer by design; they are not an independent SDK
manifest. A cross-platform CI matrix proves every portable schema is accepted
by each live registry, and the published tools resolve their capability tokens
from the contract rather than a second runtime map.

Both SDKs retain a generic tool call so runtime-discovered and
platform-specific tools remain usable. The generated manifest records tool
platforms, capabilities, annotations, input schemas, and experimental success
schemas. The live MCP `tools/list` response advertises these successful-result
schemas as `outputSchema`; all action tools share the closed `ActionResult`
schema even when their richer runtime input is not part of the portable SDK
manifest.

See [Action results](../docs/action-result-contract.md)
for the wire shape and 0.14 migration guidance.

Compatibility is tracked separately at each boundary:

| Field | Current | Meaning |
| --- | --- | --- |
| `contract_version` | `0.12.0` | Generated manifest and typed SDK shape |
| `tools_list_schema_version` | `1` | cua-driver `tools/list` extension shape |
| `capability_version` | `1` | Additive capability-token vocabulary |
| `mcp_protocol_version` | `2025-06-18` | Legacy `initialize.params.protocolVersion` and loopback HTTP compatibility version; modern stdio negotiation is endpoint-owned |

This implementation does not use WASM. UniFFI distributes the shared Rust
implementation to Python and Node. Permission identity follows the selected
runtime host. The language packages do not
generate or maintain separate MCP transports.

## Generate and verify

From `libs/cua-driver/rust`:

```bash
cargo run -p cua-driver-contract --bin cua-contract-gen -- all
cargo run -p cua-driver-contract --bin cua-contract-gen -- all --check
cargo test -p cua-driver-contract
cargo test -p cua-driver-core --test contract_parity
cargo test -p cua-driver --test schema_consistency_test \
  portable_desktop_contracts_are_accepted_by_active_backend
```

SDK loader tests live in `python/tests/test_uniffi_loader.py` and
`typescript/test/native-loader.test.mjs`. CI checks the manifest generator,
deterministically regenerates both UniFFI binding sets, verifies parity against
the live tool registry, and crosses the real Python and Node FFI loaders into a
deterministic daemon-socket fixture.

## Runtime conformance witness

The generated manifest and live `tools/list` surface describe advertised
contract shape. A separate experimental typed
[`RuntimeWitnessV0`](../docs/runtime-conformance-witness-v0.md) records
metadata-only evidence that one concrete build/platform actually exercised a
small read-only probe set. It consumes the existing capability vocabulary and
output validators; it is not another capability registry.
