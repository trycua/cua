# Turn-based control on a live window

This opt-in experiment uses existing MCP tools with an owned GTK app. It needs Python 3.11+, the MCP Python client (1.x), system Python with GTK 3 introspection and a private X11 desktop with AT-SPI. The demo clicks only its own fixture. Run the commands below from this directory in the isolated desktop.

```sh
python3 -m unittest test_live
python3 demo.py /absolute/path/to/cua-driver
python3 bench.py /absolute/path/to/parent /absolute/path/to/candidate --pairs 12
python3 bench.py /absolute/path/to/parent /absolute/path/to/candidate --pairs 12 --extra 6
```

## What to measure

The demo alternates a screenshot with and without accessibility context on a seven-button window, drops the first pair, and prints the median milliseconds for each mode. Then a second client watches the window while the actor runs two background clicks. Each click resolves its control afresh and checks an expected transition. The fixture independently reports the labels clicked in order. No model or network inference is involved.

The benchmark alternates which build goes first. Both clients use the same GTK app and public `run_steps` wait, with a unique button name per sample. The app schedules each label change just before the RPC. Each JSON line reports the requested delay, timeout, raw [wall milliseconds, matched] pairs, medians and match counts in parent/candidate order. Delay -1 means the control must never appear. An 85 ms timeout probes short waits. This bounds polling, not a native read already in flight. Use `--extra` to distinguish sparse-window startup retries from general lookup cost.

## Using the pattern

- Prefer one `run_steps` with named actions and explicit checks when the whole sequence is known. `run_script` can branch locally. Use the sample's streamed command path only when an authorized host has a source of complete commands that arrive separately.
- A separate preview client samples a single explicitly authorized window at most ten times per second. It requests display-only screenshots, skips the accessibility walk and keeps up to four distinct consecutive images in memory. The timestamps mark request start. Unchanged images are coalesced. This sampling can miss short events and consumes CPU even when nothing changes. A repaint alone proves no application outcome.
- Read `await window.after(sequence)` for the newest changed frame and `await window.context()` for optional semantic state. Never use an observer's image or tokens to authorize input. Keep the actor and observer on independent connections. Do not share either with other tasks.
- The demo accepts only two preapproved transitions. A host must authorize each complete record and supply its monotonic expiry. `stop()` drops the preview buffer and blocks further submissions. It cannot retract an RPC that already reached Driver. On interruption or lost replies, reobserve before deciding what to do. Never retry a mutation automatically.
- This is a caller example, with no new SDK or permission contract. It does not implement native takeover, modal detection, or frame-accurate cancellation. Run only with explicit consent on an isolated desktop. Do not log frame contents.
