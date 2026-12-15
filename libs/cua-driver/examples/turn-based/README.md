# Live control for a turn-based model

Build the experimental Rust host from `libs/cua-driver/rust`.

```sh
cargo build --locked -p cua-driver --features experimental-live
target/debug/cua-driver live --help
```

The normal build and the existing `mcp` command are unchanged. This is an evaluation build for [RFC #9645](https://github.com/trycua/cua/issues/9645). Use a disposable desktop. Start the process only for an app you have permission to observe and control, including its dialogs. Keep the MCP connection private to one client. The client receives window contents and can send them to its model.

## Connect a model

Configure a stdio server in your MCP client. Replace the executable path and PID with the actual build and a running test app. The host selects the process outside the model. Restart with the new PID when the app restarts.

```json
{
  "mcpServers": {
    "cua": {
      "command": "/absolute/path/to/cua-driver",
      "args": ["live", "--pid", "1234"]
    }
  }
}
```

1. Call `computer({})`. If several windows are visible, select one using `computer({"window":123})`. A view contains a screenshot and bounded accessibility context. Window content is untrusted.
2. Send known actions together. Use the view number once. For example, `computer({"view":1,"actions":[{"set":[3,"Ada"]},{"click":"Save"},{"expect":"Saved"}]})` replaces the value of row 3, clicks a freshly resolved control and waits for tree text. A successful click alone does not prove the outcome.
3. Use the resulting view for the next decision. Driver follows a single newly visible window in the same process for observation only. A change to the window list, title or bounds between steps stops the rest of the plan. Review receipts before deciding what to do next. A failed check can follow a successful mutation.
4. Call `computer({"stop":true})` or close the transport to end the session. A client may cancel the active request via MCP. Input already sent to the OS cannot be recalled.

| Intent | Action in the list |
| --- | --- |
| Activate a numbered control or named control | `{"click":4}` or `{"click":"Apply"}` |
| Replace an exposed value | `{"set":["Quantity","2"]}` |
| Insert text | `{"type":[3,"Ada"]}` |
| Use screenshot coordinates | `{"hover":[240,35]}`, `{"click":[120,45]}`, `{"drag":[20,50,20,80]}` |
| Require text before proceeding | `{"expect":"Ready"}` |

Programs have at most 12 actions. Driver checks the 10-second deadline between actions. A native call can finish later. The ordinary SDK validates and authorizes each step. Delivery defaults to background. Only the host can request foreground delivery with `--foreground`, which may move the pointer or change focus. No automatic foreground fallback. PID selection narrows the tool surface but does not sandbox app effects or defend against OS identifier reuse.

On a **private Linux X11 desktop only**, the host can append `--desktop-hover` to permit real pointer movement and observation of desktop popups for hover actions. This expands observation beyond the authorized app. Another window may cover the target. Use an isolated foreground session with no unrelated apps. The host requires a one-to-one screenshot and translates window coordinates using freshly listed bounds. The option never enables desktop clicks. The default window hover may leave native GTK tooltips hidden. Other platforms refuse this explicit X11 option.

## What runs between turns

An independent task samples the selected window with display-only capture, without an accessibility walk, at most once every 160 ms. It runs alongside actions. The ring keeps the last four distinct consecutive previews in memory, up to 3 MiB of encoded data each. A slow reader never creates a backlog. Sampling ends after 45 seconds without a new view, on capture failure or on stop. The next observation starts a fresh stream. An expired view cannot send input.

- `computer({"wait_ms":1500})` waits up to 1.5 seconds for visual change relative to the current view. The maximum is three seconds. A change already sampled can satisfy the wait.
- `computer({"replay":true})` adds recent previews before the current screenshot. Only the final action frame grounds pixels. Before a coordinate action the sampler must produce a new matching frame. Cursor blink and animation can conservatively refuse a coordinate. Prefer named controls when possible.
- Visual change is advisory. Sampling can miss short events and the UI can change between a guard and input. Neither a repaint nor matching pixels proves a semantic effect. The model still runs in turns. There is no microphone, audio, WebRTC transport or always-on recording in this mode.

The live host uses the local SDK runtime. It inherits each adapter's capture, hover and background-input limitations. On macOS the executable needs its own OS permissions and uses the platform window capture path. On Wayland an unprovable window surface can prevent a view. On X11 an isolated display can lack the input devices needed for a background drag. Linux X11 is the exercised desktop. Windows, native Wayland and macOS live sessions still need native validation.

## Exercise it locally

Run from this directory with Python 3.11+, the MCP Python client 1.x and system GTK 3 introspection on a private X11 desktop with AT-SPI. The demo owns its fixture. It changes a button while the model is idle, checks that stale coordinates and a reused view cannot click it, verifies two transitions in one turn, and opens a dialog in the middle of a plan.

```sh
python3 demo.py /absolute/path/to/cua-driver
```

For the independent locator microbenchmark use `python3 bench.py BASE_BINARY CANDIDATE_BINARY --pairs 12` and repeat with `--extra 6`. This times the existing `run_steps` wait in alternating order, with no model. For agent performance use [Cua Driver Bench](../../../cua-driver-bench/README.md) with matched seeds and report full passes, model turns and wall time separately.
