# Setup, sessions and limits

## Check the setup

```bash
cua-driver --version
cua-driver status     # is the service running, and under which limits?
cua-driver doctor     # permissions, display, screen capture
```

The commands `apps`, `computer` and `browser` use a running service, the daemon. They don't start one:

- **macOS:** `cua-driver permissions grant` starts CuaDriver.app and asks for the permissions it needs.
- **Windows and Linux:** `cua-driver serve`, in the user's own desktop session. `cua-driver autostart enable` starts it at login.

If a daemon is already running, use it. Don't restart one that someone else may be using. After an update, compare `cua-driver --version` with the version `status` prints.

`cua-driver mcp` is the same three tools over MCP. Register it in the harness, or run `cua-driver connect`; don't drive it by writing to its stdin.

Install or update only when the user asked. `check-update` only looks, and `update --apply` installs. `cua-driver skills update` refreshes this pack.

## Sessions

A session remembers the selected app, the latest view and an isolated browser. It gives no permission.

| How you run it | Your session |
| --- | --- |
| Commands in one terminal | One session for that terminal |
| `--session mail`, or `CUA_DRIVER_SESSION=mail` | The session with that name, from any terminal |
| An MCP connection | One session of its own, until it disconnects |

On Windows, a command without a console of its own can't tell which terminal it belongs to. It then asks for `--session`.

Two commands that run at the same time in one session would take each other's view. Give each task its own name.

`cua-driver session` lists sessions, `session start NAME` opens one, and `session stop [NAME]` ends one and closes the isolated browser it started. A session also ends after 30 idle minutes. A later command with the same name then starts fresh, so select the app again.

## Limits set by the host

Cua Driver has no approval prompts or modes of its own. Three things can refuse an action:

1. **The start options.** Over MCP, bringing windows forward and desktop input are off until the host starts `cua-driver mcp` with `--allow-foreground`, `--foreground` or `--allow-desktop`. With the commands, `--foreground` is your explicit choice for that one command.
2. **A policy file.** The owner can exclude apps, or turn off the user's own browser, with the file in `CUA_DRIVER_POLICY_FILE`. `cua-driver status` prints the limits in force.
3. **The application that embeds Cua Driver.** It can allow, decline or ask a person about each action.

A refusal is final for that action. Say what was refused; don't look for another route to the same result.

## Foreground

Background is the default: windows stay where they are, and the user keeps the keyboard and the pointer. Foreground can change focus and move the real pointer. Use it only when the user asked for visible control, or agreed after you asked. Say what you will bring forward and why.

A colored agent cursor shows where you act. It isn't the user's pointer, and it doesn't prove that input landed.

## Finish

Stop a recording you started, then end your session with `cua-driver session stop`. Leave the daemon and the user's apps running. Close an app only when asked, and never discard unsaved work.

Screenshots can hold private content. Look at one before you attach it to anything public.
