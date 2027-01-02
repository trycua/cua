# Cua Driver on Linux

Read this with [SKILL.md](SKILL.md) when you work on Linux.

## Before you start

Run `cua-driver doctor` as the desktop user, in the graphical session. It reports the display server, whether the accessibility bus answers, and what capture and recording can use.

What an app's controls look like to Cua Driver comes from AT-SPI, the desktop's accessibility service, over the session bus. Two things must be true:

1. **The service runs as the desktop user**, not as root. Started outside the desktop (a container, `su`, a system unit), it looks for that user's session bus on its own.
2. **Accessibility is on.** If `doctor` says it isn't: `gsettings set org.gnome.desktop.interface toolkit-accessibility true`, then restart the app.

GTK 4, Qt 6 and Chromium build their controls on first use. If a window shows none, look once more.

## Keep the user's app in front

Don't use `wmctrl -a`, `xdotool windowactivate` or similar on an app you are driving. They bring it forward.

## What works

| Desktop | Background | Foreground (`--foreground`) | Window picture |
| --- | --- | --- | --- |
| X11 | Controls by row or name. Points and hover in most apps | Everything | Yes |
| Sway and other wlroots | Controls by row or name | Pointer and keyboard | Yes |
| GNOME | Controls by row or name | Pointer and keyboard, after the user approves the system dialog | Yes, with the Cua Shell helper |
| KDE | Controls by row or name | Pointer and keyboard, with the Cua KWin helper | When the user switched it on |
| Hyprland | Controls by row or name. Points with the Cua plugin | With the Cua plugin | Yes |
| niri | Controls by row or name | Pointer and keyboard | Floating windows only |

Wayland doesn't let a program send input to a window that isn't in front. So on Wayland a control's row or name is the background route, and a point usually needs the foreground. A point works in the background when a known control lies under it. Never choose the foreground on your own: the user has to agree.

Native Wayland support is on for the desktops in the table. `CUA_DRIVER_RS_ENABLE_WAYLAND=0` turns it off, and `1` turns it on for any other. Set it where the service starts, not in your terminal.

## Capture recovery

If the picture is missing but controls are listed, keep working by row and name. Cua Driver shows a window only when it can prove that the pixels belong to that window.

- **A system dialog asks to share the screen.** It belongs to the user. Ask them, then look again.
- **GNOME:** the helper may be too old. Ask the user to run the Cua Driver installer again and sign in again.
- **KDE:** the user can switch on window capture with `cua-driver kwin-capture on`.
- **A minimized window** has no picture. Ask the user to restore it.
- If the task needs pixels now and the user agreed to it, use [desktop mode](WORKFLOW.md#desktop-mode).

Never describe a part of the whole screen as a picture of one window.

## Notes

- **Menus:** `computer menu` runs a command from a closed GTK or Qt menu. If the app would have to open the menu first, it refuses in the background.
- **Dialogs and popups** are windows of their own. `computer` lists them; switch with `--window`.
- **Small controls:** the picture is scaled down. Use `--query` and a row rather than a point for a small icon.
- **Typing on Wayland** either enters the exact text or refuses without sending a key, for example for a character the keyboard layout lacks. Replace the field's value instead.
- **Caps Lock on** blocks foreground typing on Hyprland. Ask the user to turn it off.
- **Password and keyring prompts** are drawn by the desktop itself and can block input. They belong to the user.
- **`input_busy`:** an earlier action is still finishing. Wait a few seconds, then look again.
- **Video** needs ffmpeg. On GNOME and KDE it also needs the user's approval in the screen sharing dialog.
