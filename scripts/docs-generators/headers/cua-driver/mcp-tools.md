The default `cua-driver mcp` surface offers `apps`, `browser`, and `computer`. Use `cua-driver mcp --legacy-mcp` for the individual tools on these pages. Each also runs from the shell with `cua-driver <tool> '<json-args>'` or through the daemon with `cua-driver call <tool> '<json-args>'`. Where a description or schema differs, choose a platform tab.

On Windows and Linux, bare `cua-driver mcp` owns its runtime and stops it on stdin EOF. On macOS it proxies to the installed `CuaDriver.app` daemon so Accessibility and Screen Recording grants keep the app identity; `--socket` selects an explicit daemon endpoint on every platform. See [the process model](/cua-driver/concepts/how-cua-driver-works#processes-and-sessions) for the lifecycle.

## Common parameters

These parameters have the same shape on macOS, Windows and Linux (composed from shared schema fragments and held together by a CI consistency gate).

| Parameter | Tools | Meaning |
| --- | --- | --- |
| `session` | every action and cursor tool | Cursor configuration needs a named session. For actions, this label is optional. Repeat it on every call of multi-call work; it is not sticky. Without it, the call uses the connection's private implicit session. A label is never caller identity or authorization. |
| `target` | `click`, `hover`, `drag`, `scroll`, `type_text`, `press_key` | The preferred per-call target: `{kind:"window", pid, window_id}` or `{kind:"desktop", display_id:"primary"}`. Cannot be combined with the legacy `scope`, `pid` or `window_id`. |
| `delivery_mode` | `click`, `hover`, `drag`, `scroll`, `type_text`, `press_key` | `"background"` (the default) acts without fronting or raising the target. `"foreground"` briefly fronts it, acts, and restores the previous front window: use it only after a background attempt reports it did not land. Omitted or unknown values fall back to `"background"`. |
| `include_screenshot` | `get_window_state` | Default `true` (tree and screenshot). `false` returns the tree only, for re-indexing before an element action. |
| `modifier`, `button`, `element_token` | pointer and element tools | Held modifier keys, the mouse button, and the element handle from the latest `get_window_state` row. Action tools refuse `element_index` and `snapshot_id`. |

Use `click` with `count: 2` to double-click or `button: "right"` to open a context menu. Use `hover` with a point to move over it without clicking. Use `press_key` with `modifiers` for a shortcut. A `drag` includes both the press and release. Use `get_desktop_state` with `metadata_only: "display"` or `"pointer"` to read geometry or pointer position without capturing pixels.

The first stateful call on a connection creates its implicit lifecycle session; later unnamed calls on that connection share it. The session's idle TTL is five minutes. Closing the connection, `end_session` or the idle timeout run the same cleanup. After an idle end, that connection's next session-requiring call starts the session again, with the same `session` label or none (`get_session` only reads state and does not); snapshots and element tokens from before the idle end stay retired. A label ended with `end_session` is refused with `session_ended` until `start_session` starts it again.

Each `get_window_state` read replaces the previous snapshot of that window and lists the replaced ids in `invalidated_snapshot_ids`; a token from a replaced snapshot is refused with `stale_element_token`, which names the current snapshots. Window-relative `x, y` coordinates need a screenshot read of that window in the same session first (`screenshot_context_missing` otherwise), so pass one `session` label to the read and the actions of a one-shot `cua-driver call` sequence.

A window action may omit `window_id` only when its `pid` owns exactly one eligible top-level window. With several, the driver sends no input and returns `code: "ambiguous_window_target"`, `effect: "refused"` and a message that names the candidates; retry with an exact `window_id` from that result or from `list_windows`. A `pid` with no eligible window returns `window_not_found`.

## Action results

`click`, `hover`, `drag`, `scroll`, `type_text`, `press_key` and `set_value` return these structured fields:

| Field | Type | Meaning |
| --- | --- | --- |
| `path` | string | The delivery rung that ran: `ax`, `cgevent`, `cgevent_fg`, `key_events`, `key_events_fg`, `pixel`, `x11_atspi`, `x11_pixel`, `x11_pixel_fg` or `msaa`. |
| `verified` | boolean or absent | `true`: the effect was read back through accessibility. `false`: the action ran but is unconfirmed. Absent: the tool does not verify. |
| `effect` | string | `confirmed`, `unverifiable` or `suspected_noop`. |
| `escalation` | object or absent | Present when the driver recommends the next rung: `{recommended: "px" \| "foreground" \| "page", reason}`. |

`get_window_state` may return `degraded: true` with a `degraded_reason` when the accessibility walk found no actionable elements (bridge not up, not on the session bus, or a non-accessible surface). Treat `elements: []` as incomplete then, and act by pixel on the screenshot in the same response.
