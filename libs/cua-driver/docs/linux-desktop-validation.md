# Linux representative desktop validation

Hosted CI owns the canonical Xvfb/Openbox environment and the headless Sway,
niri, GNOME, and KDE sessions. Some contracts require a real user desktop and
therefore run only when a maintainer explicitly provisions the corresponding
environment.

## Environments

| Environment | Required evidence | Current status | Preflight |
| --- | --- | --- | --- |
| GNOME/Mutter | WinRects geometry and activation, portal/libei input, portal recording, and shared renderer apps | The whole canonical matrix is accepted on hosted headless GNOME 46; on a real login, native GTK behavior, capture, and desktop scope are. Portal video remains open | Wayland user session, enabled WinRects helper, and portal grant |
| KDE/KWin | KWin-specific activation and portal behavior | The whole canonical matrix is accepted on hosted headless KWin 6.6, portal video included. No matrix is accepted on a real login | Plasma/KWin 6 Wayland session; Plasma 5.27 is rejected |
| Xvnc (TigerVNC) | The complete canonical X11 matrix, on a server that also lets a person watch the desktop | The whole canonical matrix passes on hosted TigerVNC 1.15.0. GTK3 background drag is refused there; see [action support](action-support.md#native-linux). The run is on request, not part of the hosted default | `tigervnc-standalone-server`; see [Xvnc](#xvnc) |
| Real Xorg | MPX/uinput behavior that Xvfb cannot provide | Not yet validated | Non-Wayland Xorg session with `/dev/uinput` access |
| DRM/EGL renderer | Representative WebKitGTK/Tauri accessibility tree | Not available on the hosted Sway or representative desktop hosts used so far | A real `/dev/dri/renderD128`; software-only headless rendering is rejected |

## Source ownership

The host checkout is the only checkout that commits or pushes. Sync it with:

```bash
libs/cua-driver/scripts/sync-vm-worktree.sh push user@host '~/cua'
```

The sync writes `.cua-e2e-source-sha` after transferring the worktree. The
canonical preflight validates that marker when the VM intentionally has no
`.git` directory, so reports still identify the exact host commit.

## Run

Start the command from the graphical user's systemd user manager or an
equivalent terminal inside that user's session. The wrapper rejects the wrong
desktop generation before building fixtures.

```bash
scripts/ci/linux/run-rust-e2e-desktop.sh gnome
scripts/ci/linux/run-rust-e2e-desktop.sh kde
scripts/ci/linux/run-rust-e2e-desktop.sh xorg
```

The default is the complete canonical matrix. `CUA_E2E_INTERNAL_LANE` and
`CUA_E2E_HARNESS_FILTER` remain diagnostic/maintainer controls; they do not
define a second catalog.

### Xvnc

Xvnc needs no real desktop. `x11-session.sh` starts the server, a session bus,
Openbox and picom, as the hosted X11 lanes do on Xvfb:

```bash
CUA_E2E_X_SERVER=xvnc scripts/ci/linux/x11-session.sh scripts/ci/linux/run-rust-e2e.sh
```

On GitHub, dispatch **E2E: Rust Linux interactive** with `x_server` set to
`xvnc`. Such a run does not issue a canonical certification.

## Evidence acceptance

Behavioral acceptance requires typed rows, the exact source SHA, independent
fixture-state or refusal evidence, and every action-specific desktop oracle. A
representative result without reporter-owned per-cell video may establish that
behavior, but it is recorded as lacking full evidence parity.

Full hosted parity also requires the Markdown summary, screenshots,
trajectories, and per-cell videos enforced by the reporter. Record accepted
behavior and any evidence-parity gap in `action-support.md`. A setup failure is
an environment error, never a smaller green matrix.
