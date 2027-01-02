# Look, act, check

Commands and MCP fields are the same thing in two spellings. This guide shows the commands. Add `--json` for the exact MCP result, and use `--args '{...}'` to pass the MCP arguments as they are.

## Choose the app

`cua-driver apps` lists apps with visible windows, frontmost first, with their PIDs and window IDs. It also lists displays, the user's default apps by category, and whether each browser can be used through `browser`.

- `apps select 844` chooses an app. It ends the current view.
- `apps launch "Calculator"` starts an app in the background and selects it. It also works for an app that is already running.
- `apps select 844 --focus --foreground` brings the app to the front. Use it only when the user agreed.

`computer` shows the app's frontmost window and lists the others. Switch with `computer --window 10725`, without an action in the same call.

## Look

`cua-driver computer` returns:

- **A screenshot.** The command saves it to a private file and prints the path; choose the path with `--out`. Over MCP it is in the result.
- **Numbered controls**, such as buttons, fields and links, with their current values.
- **A view number.** It names this exact picture.

Keep a view small:

| Option | Effect |
| --- | --- |
| `--query "Save\|Cancel"` | Lists only matching controls. Use it whenever you know what you want |
| `--image-only` | Leaves out the controls |
| `--max-width 800 --format jpeg --quality 75` | Makes the image smaller. Points are always pixels of the returned image |

Controls cover what the app publishes. A canvas, a game or a remote desktop often has none, so use points there. A long list shows only part of itself: use `--query`, or scroll.

## Act

| Command | MCP action | Notes |
| --- | --- | --- |
| `click --row 4`, `--name Save` or `--point 148,218` | `{"click":{"row":4}}`, `{"name":"Save"}` or `[148,218]` | `double-click` and `right-click` take the same |
| `type "Ada"` | `{"insert":"Ada"}` | At the caret |
| `type "Ada" --name Name` | `{"type":{"name":"Name","value":"Ada"}}` | Into that control |
| `type "Ada" --name Name --replace` | `{"set":{"name":"Name","value":"Ada"}}` | Replaces the text, or picks that option of a dropdown |
| `key enter` | `{"key":"enter"}` | `enter`, `tab`, `escape`, arrows and similar |
| `shortcut save` | `{"shortcut":"save"}` | By meaning, so it is right on every system |
| `menu File Save` | `{"menu":["File","Save"]}` | The exact path in the app's menu bar |
| `scroll down 5 --at 400,300` | `{"scroll":{"x":400,"y":300,"direction":"down","amount":5}}` | |
| `drag 100,200 300,200` | `{"drag":[100,200,300,200]}` | |
| `hover 80,40` | `{"hover":[80,40]}` | Reveals hover-only controls where the app allows it |
| `expect "Saved"` | `{"expect":"Saved"}` | Waits for that text among the controls |

Prefer a row or a name to a point: it still works when the layout moves. Names match exactly, and must be unique in the window. A name is looked up when its step runs, so a batch can use a control that an earlier step reveals.

**Text.** `--replace` writes the value and reads it back. If the app takes the text and doesn't show it, the batch stops and says so. Chromium and Electron editors often ignore a written value: click the field, then `type`. Paste only when typing can't work.

**Dropdowns.** Replace the value with the exact option text. That doesn't open the menu, which could raise the window.

**Several actions in one call:**

```bash
cua-driver computer --args '{"actions":[{"set":{"row":0,"value":"Ada"}},{"set":{"row":1,"value":"Blue"}},{"click":{"row":2}}]}'
```

Over MCP, `actions` needs the `view` number. A command uses the session's latest view once, and `--view 7` makes it fail unless 7 is still the latest.

A batch stops when a step fails, when `expect` doesn't see its text, when a replaced value isn't confirmed, or when a window opens or closes. The reply says which step it stopped at. Look at the new view, then continue from there; don't send the whole batch again.

## Wait

After an action, the reply waits for the window to change, up to 1.5 seconds. For a slow step, use `--wait-ms 3000`, or `--wait-for window` when a new window should open. To wait for a result, use `expect` with the text that proves it. Don't loop on a sleep.

## Desktop mode

Desktop mode shows a whole display and acts by point only. Use it for what no single app shows: the taskbar or Dock, a window of an unknown app, or a drag between two apps.

```bash
cua-driver computer desktop                 # the primary display; --display ID for another
cua-driver computer click --point 700,12
cua-driver apps select 844                  # back to one app
```

Input moves the user's real pointer and goes to whatever is in front. Over MCP the host must allow it (`cua-driver mcp --allow-desktop`); without that, you can look at the display but not act on it. Windows of apps the host excludes are blacked out, and a point on one is refused. When a window opens, closes or moves above your target, the view expires: look again.

## Check the result

The next view usually shows it. Otherwise look for what should be there: `computer --query Saved`.

- A control's new value, a closed dialog or a new row is proof. A sent click isn't.
- A control missing from a filtered or partial list isn't proof that it's gone.
- For media, selecting an item isn't playback: check that the time moves.
- For a file, read the file system. For a page, read the page.

## After a failure

- **The view expired or windows changed.** Nothing was sent. Use the new view.
- **The outcome is uncertain.** Something may have been sent. Look, then decide.
- **The background route is closed.** Try the control's row instead of a point, a keyboard shortcut, or the menu. If the user agreed to a visible window, add `--foreground`.
- **A call was interrupted.** It may have acted. Report it, and look before you go on.

## Files and the clipboard

When the outcome is a file moved, renamed or copied and you have a shell, do it there and read it back. Don't open a file manager to imitate it.

If you have only the GUI, keep each claim narrow. After a rename, press `enter`, then check the name in the list. After a drag or a paste, check that the destination holds every item. When a conflict dialog appears that the user didn't decide on, stop and ask.
