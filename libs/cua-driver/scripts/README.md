# cua-driver scripts

Install, uninstall, local-build, and VM sync helpers for cua-driver.

| Script | Purpose |
| --- | --- |
| `install.sh` / `install.ps1` | Install released cua-driver binaries |
| `install-local.sh` / `install-local.ps1` | Build this checkout as the separate `cua-driver-local` product |
| `uninstall-local.sh` / `uninstall-local.ps1` | Remove only the source-built `cua-driver-local` product |
| `uninstall.sh` / `uninstall.ps1` | Remove installed driver artifacts |
| `_install-common.sh` / `_install-common.psm1` | Shared install helper logic |
| `_install-rust.sh` / `_install-local-rust.sh` | Rust build/install internals |
| `sync-vm-worktree.sh` | Sync this checkout to verification VMs and pull artifacts back |
| `post-install-hints.txt` | User-facing hints printed by install scripts |

## KDE Plasma (KWin) desktop entry

The installer grants nothing on KWin. When `kwin_wayland` is on the `PATH`,
`install.sh` asks the installed driver for `cua-driver kwin-capture status`.
While the switch is off, it logs that KWin window capture is off and that
`cua-driver kwin-capture on` turns it on. When an earlier
`cua-driver kwin-capture on` left it on, it logs that status instead. That command writes
`$XDG_DATA_HOME/applications/ai.cua.driver.desktop` (default
`~/.local/share/applications`). `uninstall.sh` removes the entry when it names
that install.

## Stable macOS local signing

macOS Accessibility and Screen Recording grants are tied to an app's
designated requirement. An ad-hoc signature uses a `cdhash` requirement that
changes on every rebuild, so its grants do not survive the next local install.
The installer now reports whether the installed requirement is
`certificate-backed` or `ad-hoc cdhash`; an ad-hoc install always prints a
prominent warning and bootstrap instructions.

For behavior or E2E verification, require the stable path:

```bash
bash libs/cua-driver/scripts/install-local.sh \
  --release --autostart --require-stable-signing
```

`CUA_DRIVER_REQUIRE_STABLE_SIGNING=1` is the environment equivalent. Strict
mode stops before replacing the live app when no usable certificate-backed
identity is available.

For the most reliable non-interactive rebuilds, use a dedicated keychain:

```bash
SIGNING_KEYCHAIN="$HOME/Library/Keychains/cua-driver-signing.keychain-db"
security create-keychain "$SIGNING_KEYCHAIN"  # first time only
security set-keychain-settings "$SIGNING_KEYCHAIN"
security unlock-keychain "$SIGNING_KEYCHAIN"
export CUA_DRIVER_LOCAL_SIGNING_KEYCHAIN="$SIGNING_KEYCHAIN"
```

To use an existing certificate without allowing the installer to select a
different identity from that keychain, also provide its exact SHA-1 fingerprint:

```bash
export CUA_DRIVER_LOCAL_SIGNING_IDENTITY="<40-hex-character SHA-1>"
```

The installer fails closed when that exact usable code-signing identity is not
present in `CUA_DRIVER_LOCAL_SIGNING_KEYCHAIN`.

The first install creates `CuaDriver Local Signing (cua-driver-rs)` in that
keychain. Export `CUA_DRIVER_LOCAL_SIGNING_KEYCHAIN_PASSWORD` before that install
to authorize the newly imported private key for code-signing tools automatically,
then unset it. Both untrusted and trusted local certificates are accepted.
If `codesign` cannot use an existing private key non-interactively, unlock
the keychain and authorize the local signing key:

```bash
read -r -s -p 'Keychain password: ' KEYCHAIN_PASSWORD; echo
security set-key-partition-list \
  -S apple-tool:,apple:,codesign: -t private -s \
  -l 'CuaDriver Local Signing (cua-driver-rs)' -k "$KEYCHAIN_PASSWORD" \
  "$SIGNING_KEYCHAIN"
unset KEYCHAIN_PASSWORD
```

Then rerun the strict installer and grant Accessibility and Screen Recording
once. When the dedicated default keychain above exists, the installer prefers
it automatically; exporting `CUA_DRIVER_LOCAL_SIGNING_KEYCHAIN` remains the
most explicit choice.

Released installers show a telemetry notice before asking the installed binary
to record anything. Telemetry is enabled by default and can be persistently
disabled with `cua-driver telemetry disable`. Installation events use the same
consent decision as routine events. A normal uninstall preserves the pseudonymous
installation ID and preference for a future reinstall. To delete them and
local history files from older versions, use `--purge` on Unix or set
`CUA_DRIVER_RS_UNINSTALL_PURGE=1` on Windows.

Keep source commits host-owned. Verification machines should sync from this
checkout and return artifacts, not push code.

Local and released installations are removed independently:

```bash
# macOS / Linux, from the checkout
libs/cua-driver/scripts/uninstall-local.sh

# Windows, from the checkout
libs/cua-driver/scripts/uninstall-local.ps1
```

The local uninstaller leaves `cua-driver`, `CuaDriver.app`, release services,
release state, and release TCC grants untouched. It also keeps the
`com.trycua.driver.local` macOS permissions; pass `--reset-permissions` to
revoke that local grant.

The release Unix uninstaller shuts down the release service before removing
anything. It first requires the systemd/launchd supervisor to stop, then uses
the daemon PID file to validate the installed release process and invokes the
trusted installed helper as `cua-driver --expected-pid <pid> stop`. A helper
that supports this option reads daemon metadata and requires the daemon PID to
match before sending shutdown; older helpers reject this argv shape instead of
silently stopping an unrelated default-socket daemon. The uninstaller escalates
only the already-validated release PID if graceful shutdown is unavailable, and
verifies the daemon stays stopped before cleanup begins.

With a missing or stale PID file, the script performs only a narrow
release-executable process check. It never signals an ambiguous process. If
supervisor shutdown, ownership validation, process inspection, or final
shutdown verification cannot be proven safe, uninstall aborts non-zero while
the runtime is still in place.
