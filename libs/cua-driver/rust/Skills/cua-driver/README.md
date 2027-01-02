# Cua Driver agent skill

This cross-agent skill teaches an AI agent to operate native applications on
macOS, Windows, and Linux with the
[`cua-driver`](https://github.com/trycua/cua/tree/main/libs/cua-driver/rust)
CLI or MCP server.

Three tools cover everything: `apps` chooses what to work on, `computer` sees and
controls it, and `browser` works in web pages. The CLI commands and the MCP tools
are the same. Work happens in the background: windows stay where they are, and
the user keeps the keyboard and the pointer.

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

- `SKILL.md`: the three tools, the loop, the rules, and where to go next.
- `WORKFLOW.md`: looking, acting, batching, waiting, desktop mode and proof.
- `BROWSER.md`: web pages, profiles, tabs and page commands.
- `RUNTIME.md`: setup checks, sessions, the host's limits and cleanup.
- `MACOS.md`, `WINDOWS.md` or `LINUX.md`: permissions, what works in the
  background, and the limits of each system.
- `RECORDING.md`: recording a run as pictures and video.
- `EMBEDDING.md`: building Cua Driver into another application.

The agent loads `SKILL.md`, then only the linked guide needed for its next
step. Every reference ships in the pack; no separate skill installation or
repository checkout is required. The installer keeps the flat Markdown layout.

## Updates and source builds

The skill is versioned with Cua Driver releases. Back up personal edits before updating: updates replace the installed pack.
The pack version does not identify the running daemon; `cua-driver status` does. For bleeding-edge validation against a matching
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
