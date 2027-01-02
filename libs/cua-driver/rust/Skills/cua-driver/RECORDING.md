# Recording

Record only when the user asked for it. A recording keeps every action with the pictures before and after it, and optionally a video of the screen. It can hold private content.

```bash
cua-driver recording status                                  # is one already running?
cua-driver recording start /absolute/path/to/run --video     # leave out --video for pictures only
# work as usual with apps, computer and browser
cua-driver recording stop
cua-driver recording render /absolute/path/to/run demo.mp4   # optional: an edited video
```

- There is one recorder per service, and it keeps the actions of **every** session. If one is already running, it belongs to someone else: ask before you stop it.
- Use a new, empty folder for each run. Numbering starts again at 1.
- Read `status` after the start. `video_active` says whether the video is really recording, and `last_error` says why not. Steps are still recorded without the video.
- Stop the recording before the service stops, or the video is lost.
- Before you call it done, check that the files exist and that the video plays.

## What you get

Each action has its own folder, `turn-00001/` and so on:

| File | Content |
| --- | --- |
| `action.json` | The action, its arguments, the result, and the time |
| `before.png`, `after.png` | The window before and after |
| `before_state.json`, `after_state.json` | The window's controls before and after |
| `click.png` | For a click: the picture before it, with a red marker at the point |
| `evidence.json` | What was captured, and the reason for anything missing |

`screenshot.png` and `app_state.json` repeat the "after" files for older readers. An action refused before it was sent has no state or marker, and `evidence.json` says so.

`session.json` in the main folder holds the start time, and whether the video and the pointer path were recorded.

## Video by system

- **macOS 15 or later:** uses the Screen Recording permission.
- **Windows:** records every monitor. Needs ffmpeg on `PATH`.
- **Linux, X11:** records the screen. Needs ffmpeg.
- **Linux, Wayland:** depends on the desktop. GNOME and KDE ask the user in the screen sharing dialog ([Linux](LINUX.md)).

## Repeating a run

Use a recording as evidence, not as a script. Process IDs, windows, rows and points change between runs: look again and choose each target fresh.
