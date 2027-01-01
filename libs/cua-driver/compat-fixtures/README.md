# Cua Driver 0.12.6 compatibility fixtures

These fixtures lock selected stable public contract fields from the
`cua-driver-rs-v0.12.6` release tag at commit
`9eb1f481b8a12cd6ffda2ad5af21653a9e5aa9e5`.

The snapshots were derived from the release-tagged package sources, generated
bindings, `cua-driver --help`, `cua-driver manifest`, and MCP JSON-RPC responses.
The corresponding tests compare semantic fields instead of whole-process
output. This intentionally excludes executable paths, socket paths, PIDs,
session identifiers, platform-specific prose, and other volatile values.
Release version fields are checked for their documented shape rather than
frozen to `0.12.6`, because a compatible later release must change them.

- `python-package.json` locks package-root exports and callable signatures.
- `typescript-package.json` locks package subpath exports, declaration exports,
  and the generated `CuaDriver` declaration methods.
- `cli.json` lists the public commands with the options other programs use, the
  `manifest` fields, and invocations that must parse. Every command has to stay
  in `--help`, `dump-docs` and `manifest`, and every listed subcommand in
  `dump-docs`.
- `mcp.json` locks initialize, tools-list envelope/tool fields, and the
  method-not-found error category.
- `apps/` contains unchanged Rust, Python, and TypeScript applications written
  against that baseline. CI compiles or executes them against candidate
  packages.

Additive tools and package metadata are permitted. Removing
or changing an item recorded here requires an explicit compatibility decision
and an intentional fixture update.

RFC 3682 accepts a breaking native SDK click change: `ClickInput` now requires
an `ActionTarget`, a `ClickPosition` (coordinates or an element token), and an
explicit background/foreground `InputDeliveryMode`. `click` returns
`ActionResult` directly and raises `DriverError.Tool` for tool refusals. The
Python click signature is updated accordingly; the TypeScript baseline did not
freeze that method. Current language tests cover the new signatures and typed
native-window discovery and observation.

Contract 0.10 replaces the screen-size and pointer reads with
`get_desktop_state(metadata_only="display" | "pointer")` and shortcut chords
with `press_key` and `modifiers`. Contract 0.12 moves the pointer with `hover`.
Use `set_agent_cursor` to patch settings on a named session and
`get_agent_cursor_state` to read them. The package fixtures track the
replacement methods and types. The baseline applications are unchanged.

The released `cua-driver-rs-v0.28.2` UniFFI wire order is also frozen:
`ClickPosition` uses `1=Coordinates` and `2=Element`; `CapturedCoordinates` is
appended as ordinal 3. `GetWindowStateInput.max_image_dimension` is appended to
the existing record fields. Future UniFFI enum variants and record fields must
remain append-only unless an explicit compatibility decision says otherwise.

The agent cursor has one built-in look and one glide. The `motion` and `theme`
fields of `SetAgentCursorInput`, `cursor_motion` and `cursor_theme` of
`StartSessionInput`, the matching output fields and types, and the cursor motion
planner (`CursorTrajectory`, `plan_cursor_move` and related items) are removed
from the contract and both SDKs. Their records are encoded without the removed
fields, so upgrade the bindings and the native library together. The TypeScript
fixture drops `CursorTrajectoryLike`; no baseline application used these items.

RFC 2549 independently accepts one additive CLI change: `cua-driver mcp
--direct`. Bare MCP behavior remains platform-defined (direct on Windows and
Linux, signed app service on macOS), while `--socket` continues to select an
explicit service.

Release 0.88 is an accepted breaking change of the CLI: it removes the `test`
and `diagnose` aliases of `doctor` and the MCP HTTP endpoint, and options must
follow the command. 0.88.0 also dropped `connect`, `mcp-config`, `skills`,
`update`, `check-update`, `channel`, `manifest` and `doctor --fix`; 0.88.1
restores them.

The flat policy API retires `EmbeddedPermissionMode` from the two language
packages. The package fixtures now require the prompt request, reply, UI
and status types. The embedded subpath exposes `DaemonStatus`. The released
CLI flags, MCP schemas, example applications and C ABI signatures stay fixed.
