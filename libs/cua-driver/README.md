# Cua Driver

Background computer-use driver for any agents. Speaks MCP over stdio; drives native macOS apps without stealing focus.

See [MCP protocol and skills](docs/mcp-protocol-and-skills.md) for the modern
stdio profile, legacy compatibility, bundled skill resources, and HTTP limits.

## Launch on an agent display on macOS

In the same daemon session, call `agent_display({"action":"create"})`, then
pass the returned ID to `launch_app`, for example
`launch_app({"bundle_id":"com.apple.TextEdit","display_id":123})`.
This requires Accessibility access. Only online displays created by that
daemon qualify. Omit `display_id` for ordinary launch behavior.

The driver requests a hidden cold launch, moves new windows of the returned
process and checks their bounds before showing the app. It leaves existing
windows in place. macOS and apps can show a window before placement,
especially when reopening an app or using Stage Manager. Windows created
after launch are outside this operation. This is unsuitable for content
that must never appear on the user's screen.

On success, `windows` contains the new windows and their final bounds.
If no new window appears or placement fails, `WINDOW_PLACEMENT_FAILED`
includes the PID. The process may be running and hidden. Inspect it before
retrying. Remove the display with `agent_display` when finished.

## Optional visual perception (frozen: no new work)

The default MIT-licensed Driver works without model artifacts. An explicitly
installed `cua-perception` extension can parse one retained native window or
desktop screenshot into model-neutral text and icon regions. Capture and input
authority remain in Driver, and a region-derived pixel click must carry the
same one-use `capture_id` as the observation.

See the [extension and runtime contract](docs/perception-extension.md) for
installation, failure, capture, and action boundaries.

> [!WARNING]
> The extension is not MIT licensed. Its OmniParser icon detector is
> AGPL-3.0-only. Installing the extension does not change the Driver's MIT
> license. However, redistributing the extension, or offering it to users over a
> network, can require you to provide the AGPL corresponding source. If your
> organization does not accept AGPL components, do not install the extension.
> Read the [third-party notices and precautions](docs/perception-third-party-notices.md)
> before you install, redistribute, or host it.

For offline inspection of an existing PNG, the CLI also provides a local-only
mode:

```bash
cua-driver perception parse --image /tmp/window.png --capture /tmp/capture.json --json
```

This mode never registers the file as a Driver capture and its output cannot
authorize a Driver action. Its required JSON mode returns failures as
`{"ok":false,"error":{"code":"...","message":"...","retryable":false}}`;
see the extension contract for the stable codes.

**[Documentation](https://cua.ai/docs/cua-driver)** - Installation, guides, and API reference.

## Get Cua Driver

**Install Cua Driver on its own.** Cua Driver is a standalone product: it needs
no Cua Spaces, no VM and no sandbox. It runs on macOS 14 or later, Windows and
Linux, and works on the real desktop of the computer it is installed on.

```bash
/bin/bash -c "$(curl -fsSL https://cua.ai/driver/install.sh)"   # macOS and Linux
irm https://cua.ai/driver/install.ps1 | iex                       # Windows (PowerShell)
```

**Optional on a Mac: get Cua Driver with Cua Spaces.** Cua Spaces for Mac
(macOS 26 or later) is a separate product that can carry Cua Driver, run it in
the background, keep it up to date and connect Claude Code and Codex to it.
Download it from
[cua.ai/download](https://cua.ai/download). Permissions are granted to Cua Spaces,
and its Cua Driver page shows whether Cua Driver is running, with **Repair** and
**Test now**. See [how the install works](https://cua.ai/docs/cua-driver/guides/cua-spaces).

## Integration surfaces

- **Cua as an agent MCP or CLI:** MCP-capable agents connect directly to
  `cua-driver mcp`; shell-oriented agents and automation can use
  `cua-driver call`. No generated Cua language client is required.
- **Cua as an application SDK:** Python applications import `cua_driver`;
  TypeScript applications import `@trycua/cua-driver`. Both package roots call
  the same in-process native runtime through generated UniFFI bindings. The
  safe Rust SDK and generated bindings sit above a versioned C ABI; they do not
  require a daemon for direct application use.

The language packages are for client applications, not agents. They contain no
language-native MCP facade and have no `/sdk`, `/mcp`, or `/native` public
suffix. MCP remains implemented by the `cua-driver` executable as the
runtime-neutral agent boundary.

## Computer History macOS preview

> **Deprecated.** Computer History is deprecated. It is off by default, agents are no longer told to call `history_status` or `history_query`, and both tools will be removed in the release after 26 Nov 2026. To remove stored data, run `cua-driver history delete --yes`.

Nightly macOS builds can provide an opt-in, encrypted history of actions
performed through Cua Driver. The preview stores a strict metadata allowlist,
stays local, and exposes permission-gated `history_status` and `history_query`
tools for read-only agent hydration. It never stores screenshots, typed text,
clipboard contents, raw arguments or results, accessibility trees, paths,
window titles, or URLs.

See [Try the Computer History macOS
preview](docs/computer-history-preview.md) for installation, lifecycle,
inspection, deletion, and stable-channel return instructions. The [architecture
and staged plan](docs/computer-history-architecture.md) defines the format,
security boundary, release gates, and later NVIDIA OpenShell integration.

## Permission modes

`standard` is the promptless default for normal automation. `bounded` admits
only the tools and resources in a reviewed manifest. `unrestricted` requires
`--dangerously-bypass-approvals`.

The mode belongs to the process that owns the runtime and is fixed at launch:
`cua-driver serve` takes the flags, while `cua-driver mcp` and embedding hosts
use the matching `CUA_DRIVER_PERMISSION_MODE`,
`CUA_DRIVER_CAPABILITY_MANIFEST_FILE`, and
`CUA_DRIVER_CAPABILITY_MANIFEST_APPROVED` variables. Choose it before starting
the daemon; a running daemon must be restarted to change it.

Attaching to an existing logged-in Chromium profile remains explicit:

```bash
cua-driver mcp --grant existing-profile
```

An embedding application can instead provide `DriverAuthorizationHost`, and a
bounded runtime can declare `kind: existing_profile` in its manifest. Cua
Driver does not render its own authorization modal or banner.

See the hosted [permission mode
reference](https://cua.ai/docs/cua-driver/guides/permissions).

## Repository Layout

| Path                            | Purpose                                                                |
| ------------------------------- | ---------------------------------------------------------------------- |
| `rust/`                         | Cargo workspace for the daemon, UniFFI SDK, platform crates, and tests |
| `python/`                       | Python SDK, bundled-binary wrapper, and package tests                  |
| `contract/`                     | Experimental generated SDK contract and fixtures                       |
| `typescript/`                   | Generated TypeScript SDK                                               |
| `tests/fixtures/`               | Source-built GUI harness apps and shared fixtures                      |
| `rust/crates/cua-driver/tests/` | Hermetic Rust integration tests for the driver                         |
| `rust/crates/cua-driver-e2e/tests/` | Desktop E2E suites for the GUI harnesses                       |
| `scripts/`                      | Install, uninstall, local build, and VM sync helpers                   |
| `docs/`                         | Small repo-local specs that are not part of the hosted docs site       |

Start with `rust/README.md`, `rust/crates/cua-driver-e2e/tests/README.md`, and
`tests/fixtures/README.md` when changing driver behavior or tests.

The canonical GUI runners execute the complete Rust harness catalog:

```text
Linux X11/session: scripts/ci/linux/run-rust-e2e.sh
Linux Sway:        scripts/ci/linux/run-rust-e2e-wayland.sh
Linux niri:        CUA_E2E_WAYLAND_SESSION=niri scripts/ci/linux/run-rust-e2e-wayland.sh
Linux nested:      scripts/ci/linux/run-rust-e2e-inject.sh
Linux GNOME/KDE:   scripts/ci/linux/run-rust-e2e-desktop.sh <gnome|kde>
Linux real Xorg:   scripts/ci/linux/run-rust-e2e-desktop.sh xorg
Windows:           .\scripts\ci\windows\run-rust-e2e.ps1 -RequireGui
macOS:             scripts/ci/macos/run-rust-e2e.sh
```

The Sway runner creates a controlled stock-wlroots session; Nix owns the Linux
source/package gate and the optional nested `cua-compositor` session. GNOME,
KDE, real Xorg, Windows, and macOS use an existing graphical login (Windows:
an interactive console or RDP session; macOS: a logged-in session with
Accessibility and Screen Recording). See
[`docs/test-harnesses-guide.md`](docs/test-harnesses-guide.md) and, for macOS in
Lume, [`tests/runners/macos-lume/README.md`](tests/runners/macos-lume/README.md).
Keep build artifacts, VM logs, and local verification journals out of git
unless they become a stable fixture or contributor doc.

The contract-first SDK architecture is documented in
[`contract/README.md`](contract/README.md). The Rust contract crate generates
the checked-in manifest and supplies the typed inputs used by the live daemon
and UniFFI SDK.

The imported SDK bindings are generated by
`scripts/generate-uniffi-bindings.mjs`. `CuaDriver.create()` loads the native
runtime in the application process; the daemon-compatible `connect()` path is
retained for external clients. The stable native boundary is declared in
[`rust/include/cua_driver_abi.h`](rust/include/cua_driver_abi.h). That header is
generated from the Rust `#[repr(C)]` exports with
`cargo run -p cua-driver-bindgen --bin cua-driver-abi-header`; CI runs the same
command with `--check` so the implementation and distributed header cannot
drift. UniFFI separately generates its private FFI scaffolding and the Python
and TypeScript SDK bindings; that implementation-specific scaffolding is not
the stable public `cua_driver_*_v1` C contract.
Python wheels and the root/native npm packages are assembled from the same
`cua-driver-rs-v*` release artifacts and publish with the exact Rust release
version; `.github/scripts/validate_release_versions.py` rejects source drift.

For direct agent integrations, see the
[`examples/agent-sdks`](examples/agent-sdks/README.md) Codex and Claude Agent
SDK examples. They connect the agent to `cua-driver mcp` without importing a
generated Cua client.

## Muse Code

[Muse Code](https://research.meta.ai/blog/introducing-muse-code-and-muse-spark-1-2)
can use Cua Driver as a local stdio MCP server on macOS and Linux. Merge the
following entry into `$XDG_CONFIG_HOME/muse/settings.json`, or
`~/.config/muse/settings.json` when `XDG_CONFIG_HOME` is not set:

```json
{
  "mcp_servers": {
    "cua-driver": {
      "enabled": true,
      "transport": "stdio",
      "command": "/absolute/path/to/cua-driver",
      "args": ["mcp"]
    }
  }
}
```

Use the installed binary's absolute path, which `command -v cua-driver` prints.
Merge the `cua-driver` entry with any existing `mcp_servers` instead of
replacing the settings file. Start a new Muse session after saving the file;
Muse loads MCP servers at session startup.

Contributor documentation:

- `docs/cursor-themes.md` documents the default semantic cursor and custom
  dotLottie authoring contract.
- `docs/test-matrix.md` maps unit and canonical harness E2E suites.
- `docs/action-support.md` is the empirical platform behavior ledger.
- `docs/test-harnesses-guide.md` explains fixture and runner ownership.
- `docs/linux-desktop-validation.md` covers representative Linux sessions.
- `docs/linux-support-completion-plan.md` preserves the historical Linux plan.

## Claude Code registration

Register the standard MCP server:

```bash
claude mcp add --transport stdio cua-driver -- cua-driver mcp
```

The old `--claude-code-computer-use-compat` flag has been removed, and
`cua-driver` now exits with an error that names it. It had no effect on the
tool surface, so delete it from older registrations and use the command above.
There is no standalone `screenshot` tool. Use `get_window_state` for a window
tree plus screenshot, `get_desktop_state` for a full-display screenshot, and
`zoom` for a cropped region.

### Text-only models

Some model endpoints reject any request that carries an image, and one
screenshot in the history ends the session. Start the server with
`--text-only` for those models:

```bash
claude mcp add --transport stdio cua-driver -- cua-driver mcp --text-only
```

The MCP process then sends every tool that accepts `include_screenshot` a
`false` value and replaces any image the driver still returns (for example
from `zoom` or `get_desktop_state`) with a text note. Text, `snapshot_id`, and
`element_token` values are unchanged, so the model works from the
accessibility tree. `--text-only` cannot be combined with
`CUA_DRIVER_MCP_ENVELOPES=1`.

If the daemon stops or restarts, the standard stdio proxy keeps the MCP
connection open. The next tool list or tool call reconnects using the same
startup rules, including automatic launch of the installed app on standalone
macOS. If reconnection fails, the request returns an error and a later request
can try again. The proxy never replays an interrupted call. Refresh window
state before using snapshot IDs or element tokens after a restart.

## macOS process identity and permissions

macOS attributes Accessibility and Screen Recording grants to a responsible app identity, not simply to an executable path. Use one of these supported launch modes:

- **Standalone:** install `CuaDriver.app`, grant permissions to it, and start its daemon with `cua-driver permissions grant`. The installed `cua-driver mcp` CLI may proxy through this daemon automatically.
- **Explicit direct MCP:** `cua-driver mcp --direct` makes the MCP process own
  its runtime. On macOS this deliberately uses the spawning host's TCC
  attribution and does not provide the AppKit cursor overlay without a
  certified host adapter.
- **Embedded:** have the macOS app that owns the grants use the generated `EmbeddedCuaDriverHost` to spawn a private daemon and return both SDK and MCP connection details. The daemon stays in the app's responsibility chain and inherits its grants. A gateway, terminal, or unrelated helper must not spawn the daemon on the app's behalf. `@trycua/cua-driver/embedded` is an organizational alias for the same Rust host exported at the package root; it has no separate lifecycle implementation.

Directly spawning a raw `cua-driver serve` outside `CuaDriver.app` without embedded mode is unsupported: it has no stable bundle identity for TCC attribution. Do not grant permissions to arbitrary binary paths or rely on that configuration in production. See [`rust/Skills/cua-driver/EMBEDDING.md`](rust/Skills/cua-driver/EMBEDDING.md) for the embedding contract and examples.

## Publishing the agent skill to ClawHub

The canonical skill source is `rust/Skills/cua-driver`. It is published as one
cross-platform ClawHub skill at `@cua/driver`; the bundle includes the
macOS, Windows, and Linux documents. Direct installs through `cua-driver skills
install` still keep only the host OS document unless `--all-platforms` is used.

ClawHub releases have their own explicit license boundary. The repository stays
under MIT, while every skill copy published through ClawHub is distributed
under MIT-0. Before a release, retain an internal record that Cua AI has the
right to distribute every bundled file under MIT-0.

Pull requests that change the skill run a publish dry-run with the pinned
ClawHub CLI. A real release is available only through the
`ClawHub: cua-driver skill` workflow's manual dispatch. The publish job requires
all of the following:

1. Dispatch the workflow from `main`.
2. Enter a version that matches both `rust/Cargo.toml` and the `metadata.version` field
   in `rust/Skills/cua-driver/SKILL.md`.
3. Confirm the MIT-0 rights check in the workflow form.
4. Configure a repository Actions secret named `CLAWHUB_TOKEN` for a publisher
   that can release under the selected owner. The default owner is `cua`.

The workflow pins the ClawHub CLI, records the source repository, commit, ref,
and path, and uploads the JSON publish result as an Actions artifact.

After publishing, inspect and scan the exact version, then install it into an
empty work directory:

```bash
npx --yes clawhub@0.23.1 inspect @cua/driver --version 0.8.3 --files
npx --yes clawhub@0.23.1 scan --slug driver --version 0.8.3 --update
npx --yes clawhub@0.23.1 --workdir /tmp/cua-driver-clawhub-smoke \
  install @cua/driver
```

Confirm that `MACOS.md`, `WINDOWS.md`, and `LINUX.md` are present, run
`cua-driver doctor`, and perform a read-only `list_apps` call through OpenClaw.
If a release is faulty, publish the last known-good content as a new patch
version. Do not delete the current latest version before a replacement exists.
