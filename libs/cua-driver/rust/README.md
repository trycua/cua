# cua-driver Rust workspace

This directory is the standalone Cargo workspace for the driver daemon, platform
implementations, testkit, and helper crates.

## Crates

| Crate | Purpose |
| --- | --- |
| `cua-driver` | Main CLI/MCP daemon and hermetic integration tests |
| `cua-driver-e2e` | Desktop E2E suites that the canonical OS runners select; never shipped |
| `cua-driver-core` | Shared protocol, tool models, config, and CDP helpers |
| `platform-macos` | macOS AX, capture, input, browser, and daemon support |
| `platform-windows` | Windows UIA, capture, input, overlay, and diagnostics |
| `platform-linux` | Linux AT-SPI, X11/Wayland, capture, and input support |
| `cua-driver-testkit` | Test-only helpers for spawning the daemon and parsing responses |
| `cua-driver-uia` | Windows UIAccess worker |
| `cua-driver-shell-launch` | One-shot Windows shell helper embedded in the SDK |
| `cursor-overlay` | Cross-platform semantic cursor renderer and bounded compiled-theme loader |
| `cursor-theme-cli` | Short-lived dotLottie validation, compilation, preview, and installation sidecar |

Platform crates are selected with `cfg(target_os)` from the main driver crate.
Keep platform-specific behavior inside the matching `platform-<os>` crate.

## Local daemon sessions

The [internal protocol](scripts/daemon-lanes/protocol.md) pairs one ordered
JSON command and event stream with a read-only local frame ring. See the
[TLA+ model](crates/cua-driver/models/daemon_lanes.md) for the concurrency
properties and the [Linux replay](scripts/daemon-lanes/README.md) for the
performance comparison and reproduction steps.

## Build

```bash
cargo build -p cua-driver
cargo build -p cua-driver --release
```

The Python wrapper and install scripts expect the built binary at
`target/<profile>/cua-driver` (or `cua-driver.exe` on Windows), unless
`CUA_DRIVER_BINARY` is set.

To build the Windows SDK for embedded hosts, build its helper first for the
same target. For example, from this directory in PowerShell:

```powershell
$target = "x86_64-pc-windows-msvc" # or aarch64-pc-windows-msvc
cargo build --locked --release --target $target -p cua-driver-shell-launch
$env:CUA_DRIVER_SHELL_HELPER = (Resolve-Path "target/$target/release/cua-driver-shell-launch.exe").Path
cargo build --locked --release --target $target -p cua-driver-sdk
```

The release workflow signs the helper before embedding it. Distribute the
resulting SDK DLL as usual; no helper needs installing on PATH. The build
variable is not consulted at runtime. A build without the image refuses
shell launches in elevated embedded hosts. The standalone CLI does not need
this step because it already implements the same private helper entry point.

## Formatting

The supported Rust toolchain and `rustfmt` component are pinned in
`rust-toolchain.toml`. Install [rustup](https://rustup.rs/) and run the
canonical formatting check from this directory:

```bash
cargo fmt --all -- --check
```

To apply formatting, omit `--check`:

```bash
cargo fmt --all
```

## Tests

Default tests should be headless and safe for CI:

```bash
cargo test -p cua-driver-core
cargo test -p cua-driver --test protocol_schema_test
```

GUI and VM-backed tests live in `cua-driver-e2e`, are marked `#[ignore]`, and
require a built driver, harness apps from `../tests/fixtures/build/`, and a
real interactive desktop session:

```bash
cargo build -p cua-driver
cargo test -p cua-driver-e2e --test harness_appkit_test -- --ignored --nocapture
cargo test -p cua-driver-e2e --test harness_wpf_test -- --ignored --nocapture
```

See `crates/cua-driver-e2e/tests/README.md` for the desktop E2E suites and
`crates/cua-driver/tests/README.md` for the hermetic driver tests.

Testkit-owned daemons use a temporary `CUA_DRIVER_RS_HOME` on every platform.
On Windows this isolates driver state without redirecting `LOCALAPPDATA`,
`APPDATA`, or `USERPROFILE`, which Windows app discovery needs. Explicit caller
environment values take precedence; `SHARE_HOST_STATE` opts a testkit spawn out
of isolation. Use separate roots for independent driver instances. This isolates
files, not the operating system's credential store.

## Generated Outputs

- `target/`: Cargo output, ignored.
- `test-apps/harness-*/`: staged harness apps, ignored.
- `test-apps/README.md`: explains how staged harness outputs are produced.

## Permission Policies

Set `CUA_DRIVER_POLICY_FILE` on the daemon to enforce a deny-by-default policy
on all tool calls from MCP and CLI clients. Supported paths are:

- `.yaml` / `.yml`: a single YAML policy file.
- `.rego`: a single Rego policy file.
- A directory: all top-level `.rego` files are loaded in sorted order.

If `CUA_DRIVER_POLICY_FILE` is **unset**, the driver keeps its
backward-compatible behavior with no policy enforcement. If it is **set to a
path that does not exist, or that fails to load**, startup is a hard error: the
daemon refuses to expose an action endpoint rather than silently running
unconstrained.

YAML policies allow unconstrained tools through `allow.tools`, constrained
calls through `allow.rules`, and explicit overrides through `deny.tools`:

```yaml
allow:
  tools: [get_window_state, get_desktop_state, scroll, wait]
  rules:
    - tool: click
      constraints:
        x: { min: 0, max: 1920 }
        y: { min: 0, max: 1080 }
    - tool: type_text
      constraints:
        text: { max_length: 1000, pattern: "^[a-zA-Z0-9\\s]+$" }
    - tool: launch_app
      constraints:
        app:
          allowed: [Calculator, TextEdit, Safari]
deny:
  tools: [kill_app, browser_download]
```

Rego policies must expose a boolean rule at `data.cua.policy.allow`. The input
shape is `{ "server": "cua-driver", "tool": <name>, "arguments": <object> }`.
Regorus evaluates policies inside the daemon; no OPA service is required.
