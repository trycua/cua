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
| `cursor-overlay` | Agent cursor state, tile rasterizer, and the one overlay host behind each platform's window |

Platform crates are selected with `cfg(target_os)` from the main driver crate.
Keep platform-specific behavior inside the matching `platform-<os>` crate.

## Local daemon sessions

The [internal protocol](scripts/daemon-lanes/protocol.md) pairs one ordered
JSON command and event stream with a read-only local frame ring. See the
[TLA+ model](crates/cua-driver-live/models/daemon_lanes.md) for the concurrency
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

## Capture visibility and session context

`CuaDriver::create_with_excluded_apps(ExcludedAppsPolicy::sensitive())`
enables the password-manager preset in an embedded runtime. Add app identifiers
to `exclude_bundle_ids` or OS process IDs to `exclude_pids`. A host can instead
use `create_with_policy_file` to load the same YAML or JSON document as the
daemon. An `excluded_apps` section augments the host's tool restrictions.
Invalid configuration fails at creation. Changing a loaded exclusion file
blocks image and input operations until the original file is restored or
the runtime is restarted.

```rust
use cua_driver_sdk::{CaptureFilter, CuaDriver, DriverError, ExcludedAppsPolicy};

async fn inspect() -> Result<(), DriverError> {
    let driver = CuaDriver::create_with_excluded_apps(ExcludedAppsPolicy::sensitive())?;
    let context = driver.active_context().await?;
    if !context.excluded && !context.screen_locked {
        if let Some(id) = context.frontmost_window_id {
            let filter = CaptureFilter {
                include_window_ids: vec![id],
                ..Default::default()
            };
            let frame = driver.capture_frame(context.display_id, filter).await?;
            println!("{} by {}", frame.width, frame.height);
        }
    }
    driver.shutdown().await
}
```

`capture_frame` returns raw pixels in an embedded runtime. Use
`get_desktop_state_filtered` or `get_window_state_filtered` for ordinary SDK
observations. An empty filter preserves the original capture. A per-read filter
can further narrow the policy. Exclusions take precedence over included windows.
On macOS, a filtered display capture leaves out the menu bar. Set
`include_menu_bar` to keep it whenever the driver can verify that no excluded
app owns the menu bar or a status item.

`screen_lock()` returns the current state. Pass the last state and a timeout
of up to 30,000 ms to `wait_for_screen_lock_change`. A timeout returns the
current state. Core hosts can use `Session::run` with `ActiveContextInput`
or `ScreenLockInput`. A missing monitor, title or document is represented
by `None`. Treat `Unknown` and `Unavailable` as distinct from `Unlocked`.

For C ABI v1.1, pass `excluded_apps` or `policy_file` in the existing creation
options. The additive `cua_driver_active_context_v1`, `cua_driver_screen_lock_v1`
and `cua_driver_capture_filtered_v1` functions use the existing cancellable
operation and callback ownership rules. The filtered entry point requires a
nonempty `capture_filter` in the desktop arguments. For a session or window
capture, use the existing invoke functions with the corresponding tool name
and the same JSON arguments. See [the public header](include/cua_driver_abi.h).

## Default and preferred apps

Call `driver.default_apps().await?` or `session.default_apps().await?` when
choosing an app. The returned `DefaultApps` has optional `browser`, `mail`,
`editor`, `pdf`, `terminal`, `music`, `chat`, and `notes` fields. Each
`PreferredApp` gives the display name, native identifier and source. Python
exposes `await driver.default_apps()` and TypeScript exposes
`await driver.defaultApps()`.

The driver checks native URL and file handlers first (`os_default`). For
categories without a permitted handler, it prefers a running third-party app
(`running`), then an installed one (`installed`). A stock app is the fallback.
The driver uses LaunchServices on macOS, XDG MIME associations on Linux and
Windows shell associations on Windows. It caches native candidates for two
seconds and applies the current host and session exclusions on each read.
A missing category means there is no verified, permitted choice.

`cua-driver list_apps` and the MCP `list_apps` tool include `default_apps`
alongside the inventory. Pass `{"defaults_only":true}` to skip that inventory.
The compact `apps` tool includes just the preferred names when the session has
`list_apps` access. Reading `active_context` does no app discovery.

For web navigation with no app specified, send
`launch_app({"urls":["https://example.org/"]})`. The driver checks the
original URLs and the OS default browser before opening them. A hidden
default returns `app_excluded` even when `default_apps()` suggests another
app. Changing the default invalidates approval for the previous recipient.
On macOS, the usual background activation rules still apply. Explicit
app targets and non-web file or protocol handlers keep their existing
behavior.

## Native browser tabs

Use the PID and native window ID from `list_windows`. The driver reads
browser controls with macOS Accessibility, Linux AT-SPI or Windows UI
Automation. This works independently of browser debugging and requires
no Apple Events permission. The host still needs access to the native
accessibility service.

```rust
let report = driver.browser_window_tabs(pid, window_id).await?;
if let Some(tab) = report.tabs.iter().find(|t| t.active == Some(false)) {
    driver.select_browser_tab(pid, window_id, tab.tab_ref.clone()).await?;
}
```

Both methods are also available on a driver session. Python exposes
`await driver.browser_window_tabs(pid, window_id)` and
`await driver.select_browser_tab(pid, window_id, tab_ref)`. TypeScript
uses `await driver.browserWindowTabs(pid, windowId)` and
`await driver.selectBrowserTab(pid, windowId, tabRef)`, with a `bigint`
window ID. The full MCP registry and CLI accept the same snake_case names.

The report identifies the product and engine family. Only `available`
reports can include tabs or an active page. Private, incognito and guest
windows return `private` with no tab references, titles or page. An
unrecognized window mode, hidden controls or an incomplete walk returns
`unknown` and withholds the same data.
Other applications return `not_browser`. An excluded app refuses the whole
operation. Tab state, titles, host and HTTP(S) origin are optional. A
title containing URL syntax is withheld and the URL never includes a path,
credentials, query or fragment.

Keep the returned `tab_ref` in the same session and window. In the CLI,
supply the same named `session` for both calls. Selection can
activate that window. It succeeds only after the native provider confirms
selection. For a stale reference or unconfirmed selection, read the strip
again before retrying. A native reference cannot be used as a CDP target.

## Permission Policies

Set `CUA_DRIVER_POLICY_FILE` on the daemon to enforce restrictions on all
tool calls from MCP and CLI clients. An allowlist denies unlisted tools.
Supported paths include the following.

- `.yaml` / `.yml` / `.json` for a single policy document.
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
  tools: [kill_app, browser_cdp]
```

Rego policies must expose a boolean rule at `data.cua.policy.allow`. The input
shape is `{ "server": "cua-driver", "tool": <name>, "arguments": <object> }`.
Regorus evaluates policies inside the daemon; no OPA service is required.
