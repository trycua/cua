# Cua Driver agent skill

This cross-agent skill teaches an AI agent to operate native applications on
macOS, Windows, and Linux with the
[`cua-driver`](https://github.com/trycua/cua/tree/main/libs/cua-driver/rust)
CLI or MCP server.

It covers the canonical snapshot-action-verify loop, exact window addressing,
accessibility and pixel actions, background/foreground delivery, browser
automation, session recording, and
platform-specific limitations. The skill
defaults to background delivery and requires structured refusal or observed
failure before a caller escalates to foreground input.

## Install Cua Driver

macOS or Linux:

```bash
/bin/bash -c "$(curl -fsSL https://cua.ai/driver/install.sh)"
```

Windows PowerShell:

```powershell
irm https://cua.ai/driver/install.ps1 | iex
```

Then verify the current host:

```bash
cua-driver doctor
```

On macOS, the installed `CuaDriver.app` needs Accessibility and Screen
Recording permission; `MACOS.md` explains how to grant it, including through
an MDM profile or, when the owner authorizes it, an agent. On Windows, the
daemon must run in an interactive user desktop rather than Session 0. On
Linux, the daemon must share the graphical session and AT-SPI session bus.

## Install the skill

From ClawHub:

```bash
clawhub install @cua/driver
```

Or let the installed driver add the version-matched skill to detected agent
directories:

```bash
cua-driver skills install
```

The direct installer keeps only the current host's platform guide by default.
Use `--all-platforms` when the agent assists users across operating systems.
`cua-driver skills update` refreshes the pack to match a later driver release;
driver upgrades run it for you when the pack is installed. A plain copy in an
agent folder receives no updates: `--replace-copies` turns it into a link.

## Reading order

- `SKILL.md`: lean entrypoint, mandatory safety rules, and task-based routing.
- `WORKFLOW.md`: exact targets, bounded snapshots, coordinates, action semantics,
  verification, filesystem and clipboard proof.
- `RUNTIME.md`: preflight, transport/session ownership, authorization, cursor,
  and cleanup.
- `MACOS.md`, `WINDOWS.md`, or `LINUX.md`: host-specific launch, capture,
  accessibility, input delivery, permissions, and refusal boundaries.
- `BROWSER.md`: attaching to or launching a browser, window binding,
  tab commands, trusted input and native fallbacks.
- `VISUAL.md`: frozen (no new work). Load it only when the user explicitly asks for
  visual-region parsing or `jev-use`.
- `RECORDING.md`: trajectory evidence and MP4 capture.
- `EMBEDDING.md`: embedding the driver into another host application.

The agent loads `SKILL.md`, then only the linked guide needed for its next
step. Every reference ships in the pack; no separate skill installation or
repository checkout is required. The installer keeps the flat Markdown layout.

## Browser model

The packed `browser` tool accepts a `pid` or `app` name to select and act
in the same call. Without a selector it uses the selected or frontmost
supported browser. The driver verifies the process, binds the
window and checks access before sending commands to a tab. Each turn
returns a condensed page view. See [Browser](BROWSER.md) for consent,
tab selection and the API for each transport.

## Recording

Session recording captures before/after state, screenshots, action metadata,
and optional MP4 video. macOS uses ScreenCaptureKit. Windows and Linux X11
encode the driver's own display capture with ffmpeg. Native Wayland uses
compositor-specific capture.
Availability is reported honestly when a host dependency or portal grant is
missing. See `RECORDING.md`.

## Updates and source builds

The skill is versioned with Cua Driver releases. Back up personal edits before updating: updates replace the installed pack.
The pack version does not identify the running daemon; inspect the live tool
schema when versions differ. For bleeding-edge validation against a matching
source build (not an arbitrary installed release):

```bash
cua-driver skills install --from main
```

From a local checkout, `libs/cua-driver/scripts/install-local.sh` installs the
source-built macOS driver as `cua-driver-local` and `CuaDriverLocal.app`, without
replacing the release installation. Keep standalone and embedded identity rules from
`MACOS.md` and `EMBEDDING.md`; launching a raw binary is not a substitute for
the stable app identity that owns macOS TCC grants.

## License

Repository source files are MIT licensed. Copies published through ClawHub are
distributed under MIT-0, as required for ClawHub skills.
