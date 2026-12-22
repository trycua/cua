# Lume

CLI and framework for macOS and Linux VMs using Apple Virtualization Framework.

**[Documentation](https://cua.ai/docs/lume)** - Installation, guides, and API reference.

## Vanilla macOS VMs

Create a fresh macOS VM from an Apple restore image with the offline unattended
setup enabled:

```bash
lume create macos-tahoe --ipsw ~/Downloads/macos-tahoe.ipsw --unattended tahoe
lume run macos-tahoe
```

The built-in `sequoia` and `tahoe` presets configure the installed guest
without GUI automation. They create the `lume` user, enable SSH, configure
autologin, and disable sleep and screen locking. The default SSH credentials
are `lume` / `lume`.

Tahoe is E2E verified from a local IPSW. Sequoia can still present the
Accessibility step of Setup Assistant on its first display boot; this is
tracked in [#2155](https://github.com/trycua/cua/issues/2155).

To use the other built-in preset, replace `tahoe` with `sequoia` in the
`--unattended` option and choose a matching VM name.

## Optional dependencies

The `lume sip` command uses `vncdotool` to control macOS Recovery over VNC.
Install it only if you need to enable or disable SIP:

```bash
pip3 install vncdotool
```

Other Lume commands do not require this package.

## Telemetry

Lume telemetry is enabled by default and records pseudonymous installation,
release, command, and API-event metadata. It does not collect prompts,
VM/image names, file paths, command arguments, or VM contents.

```bash
lume config telemetry status
lume config telemetry disable
lume config telemetry enable
lume config telemetry reset-id
```

`LUME_TELEMETRY_ENABLED` overrides the persisted preference for the current
process. A normal uninstall preserves the preference and pseudonymous installation
ID so a reinstall is recognized as returning. `uninstall.sh --purge` deletes
the ID, markers, configuration, cache, and VMs.

See [Telemetry and privacy](../../docs/content/docs/reference/lume/telemetry.mdx)
for the exact schema-v3 events, integrity controls, and excluded data.

## Linux clipboard in the native window

Run `spice-vdagent` in the Linux desktop session for clipboard sharing.
Command-C and Command-V, the Edit menu, and the toolbar send Ctrl-C and Ctrl-V
to the focused application. These actions use the default SPICE clipboard device
and work without SSH or a VNC listener.

**Before copying in a terminal**, select **Edit → Use Terminal Shortcuts**
to send Ctrl-Shift-C and Ctrl-Shift-V. Plain Ctrl-C can interrupt a running
command. This option applies to the whole VM window until you turn it off
or restart the viewer. Lume cannot detect which guest application has focus.
