`cua-driver mcp` serves these three tools. The same tools are commands: [`cua-driver apps`](/cua-driver/reference/cli/tools#cua-driver-apps), [`computer`](/cua-driver/reference/cli/tools#cua-driver-computer) and [`browser`](/cua-driver/reference/cli/tools#cua-driver-browser). With `--json` a command prints the MCP result, and with `--args` it takes the MCP arguments.

On Windows and Linux, bare `cua-driver mcp` owns its runtime and stops when its stdin closes. On macOS it connects to the installed `CuaDriver.app` daemon, so the Accessibility and Screen Recording permissions stay with the app. `--socket` selects a daemon on every platform. See [the process model](/cua-driver/concepts/how-cua-driver-works#processes-and-sessions).

## How a turn works

1. `apps({})` lists apps, windows and displays. `apps({"select": 844})` chooses one.
2. `computer({})` returns a screenshot, numbered controls and a `view` number.
3. `computer({"view": 1, "actions": [{"click": {"name": "Send"}}]})` acts on that view and returns the next one. A view is good for one call, so a click can't land on a screen that the agent hasn't seen.

An action names its control by `row`, by exact `name`, or by a point `[x, y]` in the screenshot. A batch takes up to 12 actions. It stops at the first failure, or when a window opens or closes, and the reply says at which step.

## What the host allows

Some input can disturb the user, so it is off until the host starts the server with a flag:

| Flag | Allows |
| --- | --- |
| `--allow-foreground` | Bringing windows forward with `apps` and `browser` |
| `--allow-desktop` | Input to a whole display, with the real pointer |
| `--foreground` | Both of these, and foreground input to an app in `computer` |

Seeing a whole display needs no flag. A [host policy](/cua-driver/guides/permissions) can take away more.

## Refusals

A refused call has `isError: true`, and its text says what was refused and what to do next. When a reason code applies, `_meta["ai.cua/live"].error` holds the `code` and the number of the failed `step`. Common codes:

| Code | Meaning |
| --- | --- |
| `excluded_app_blocked` | The host keeps this app away from agents |
| `desktop_mode_not_allowed` | The host doesn't allow desktop input |
| `background_unavailable` | This input can't reach the app without bringing it forward |
| `screen_locked` | The screen is locked. Nothing was sent |
