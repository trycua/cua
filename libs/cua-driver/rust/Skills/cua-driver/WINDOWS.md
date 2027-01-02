# Cua Driver on Windows

Read this with [SKILL.md](SKILL.md) when you work on Windows.

## Before you start

```powershell
cua-driver doctor
cua-driver status
```

**Use the user's own desktop session.** Windows runs services in Session 0, which has no desktop. There, apps can't be listed, shown or controlled, and Cua Driver refuses. Over SSH you are usually in Session 0, so start the service in the user's session instead:

```powershell
cua-driver autostart enable    # once: starts it at every sign-in
cua-driver autostart kick      # start it now
```

Then use the commands as usual, or connect over MCP with `cua-driver mcp --socket \\.\pipe\cua-driver`.

If Cua Driver is missing, ask the user before you install it:

```powershell
irm https://cua.ai/driver/install.ps1 | iex
```

## Keep the user's app in front

Don't use `Start-Process`, `SendKeys`, AutoHotkey or similar on an app you are driving. They bring it forward or move the real pointer.

| Intent | Command |
| --- | --- |
| Start an app | `cua-driver apps launch "Calculator"` |
| Open a file in an app | `cua-driver apps launch "Notepad" --url C:\Users\me\notes.txt` |
| Take a screenshot | `cua-driver computer --image-only` |
| Save, copy, find | `cua-driver computer shortcut save` |

`apps launch` also works for packaged apps from the Microsoft Store. Their window can take a second to appear: run `apps` again if it isn't listed.

## What works in the background

A control's row or name uses Windows UI Automation and works even when the window is covered. Prefer it. These cases behave differently:

- **Points in a covered window.** Refused when another window lies over that point. Use a row.
- **Packaged apps** (Calculator, Notepad, Settings) ignore raw mouse messages. A point works only when a control lies under it.
- **Chrome, Edge and Electron pages** ignore background clicks and key combinations. Use `browser`, or a control's row.
- **LibreOffice, terminals and some WPF apps** drop background keys. Select the control by row, or use `--foreground` with the user's agreement.
- **Games and custom-drawn surfaces** need `--foreground`.
- **Dropdowns:** replace the value with the exact option text.
- **Text that isn't there yet.** Some apps publish a new value late. Look again before you type it a second time.
- **Ctrl+Tab and Ctrl+1 to 9** bring a browser forward. Use `browser tab`.

When a background action can't land, Cua Driver refuses. It never raises the window on its own.

## Apps that need administrator rights

`apps launch` starts apps as a standard user, even if Cua Driver runs as administrator. An installer or uninstaller that checks for administrator rights then stops.

1. Ask the user. Starting a program as administrator is their decision, and only they can approve the Windows prompt (UAC): it appears on a protected desktop that Cua Driver can't see.
2. After they started it, work with its window as usual.
3. Windows blocks input from a standard process to an administrator window. If Cua Driver reports that, tell the user. The sign-in task runs the service with the user's highest rights, so the commands can often do what an MCP process started by an editor can't.

## When something is off

| What you see | What to do |
| --- | --- |
| `doctor` reports Session 0 | `cua-driver autostart kick`, from the signed-in user's session |
| Autostart is registered but not running | `cua-driver autostart kick` |
| `permission-denied` from `autostart status` | Check again from an administrator terminal. Don't register it again |
| A started app has no window | Run `apps` again after a second |
| No video in a recording | Install ffmpeg on `PATH`. Pictures and steps are recorded without it |

`browser` works with Chrome, Edge, Brave and Chromium. For Firefox, and for web views inside other apps, use `computer`.
