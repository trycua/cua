# Cua Driver action and icon catalog

**Status:** Semantic source catalog for cursor theme profile v2

**Source:** Cua Driver public contract and platform tool registries

**Scope:** Public MCP/CLI-callable tools and their meaningful runtime action
variants. Internal implementation helpers are excluded.

## What is being cataloged

A public tool name is not always a complete action identity.

For example, `click` may resolve to:

- an accessibility action or a pixel action;
- background or foreground delivery;
- a window target or the full desktop;
- left, right, or middle button;
- one, two, or three clicks.

The icon system should therefore resolve a call into:

```text
surface.intent.target.delivery.qualifiers
```

Examples:

```text
native.click.px.background.left.single
native.click.px.foreground.left.single
native.click.ax.background.press
native.scroll.desktop.down.page
browser.bind
browser.cdp
```

Foreground and background are separate resolved actions, but they should not
need unrelated illustrations. A maintainable asset system uses:

1. a base intent glyph or animation (`click`, `type`, `scroll`, `drag`);
2. a targeting treatment (`ax`, `px`, `desktop`, `browser`);
3. a host-rendered delivery chip (`background`, `foreground`);
4. a small qualifier where it changes the visible gesture (`right`, `double`,
   `down`, `page`, and so on).

## Canonical variant vocabulary

### Targeting

| Token             | Meaning                                               | How it is selected                        |
| ----------------- | ----------------------------------------------------- | ----------------------------------------- |
| `ax`              | Accessibility-addressed element action                | `element_token`                           |
| `px`              | Window-local pixel action                             | Window target plus `x`/`y` coordinates    |
| `focused`         | Acts on the target's currently focused control        | No element or point supplied              |
| `desktop`         | Screen-absolute action                                | `scope:"desktop"` without a window target |
| `browser`         | Command on a bound browser tab                       | `browser_cdp`                             |

### Delivery

| Token                   | Meaning                                                             |
| ----------------------- | ------------------------------------------------------------------- |
| `background`            | Targeted delivery without raising or fronting the target            |
| `foreground`            | Briefly front target, act, then restore the previous foreground app[^restore] |
| `persistent_foreground` | `bring_to_front`; target stays foreground                           |
| `fixed_background`      | Linux low-level operation whose contract never fronts               |
| `none`                  | Read-only or lifecycle operation with no input-delivery posture     |

[^restore]: On Linux X11 (and XWayland) every foreground action gives the
    focus back, except that input which opened a menu leaves the target
    focused, with `focus_outcome: "menu_open"` and a sentence in the result,
    since giving the focus back would close the menu. On Wayland,
    right clicks, `set_value`, double clicks, `scroll`, and `drag` leave the
    target focused (niri restores the last three), and the Hyprland
    foreground extension never restores
    ([action support](action-support.md)). The Wayland restore does not
    detect a menu: a `press_key` that opens one gives the focus
    back, and the menu closes.

The desktop input family exposing `delivery_mode` is:

```text
click
drag
type_text
press_key
scroll
```

`browser_cdp` routes tab commands in the background by default. A caller
may request foreground delivery for a command that can activate the window.

### Gesture qualifiers

| Dimension           | Values                                                    |
| ------------------- | --------------------------------------------------------- |
| Button              | `left`, `right`, `middle`                                 |
| Click count         | `single`, `double`, `triple`                              |
| AX click action     | `press`, `show_menu`, `pick`, `confirm`, `cancel`, `open` |
| Scroll direction    | `up`, `down`, `left`, `right`                             |
| Scroll unit         | `line`, `page`                                            |

Modifiers such as Command, Control, Alt/Option, and Shift belong in the
animation payload or label. They do not require separate base icons.

## Resolved native input actions

These are the action identities that should drive cursor animations.
Brace-delimited values are finite variants, not literal asset names.

| Public tool      | Resolved action keys                                                                       |
| ---------------- | ------------------------------------------------------------------------------------------ |
| `click`          | `native.click.ax.{background\|foreground}.{press\|show_menu\|pick\|confirm\|cancel\|open}` |
| `click`          | `native.click.px.{background\|foreground}.{left\|right\|middle}.{single\|double\|triple}`  |
| `click`          | `native.click.desktop.{left\|right\|middle}.{single\|double\|triple}`                      |
| `drag`           | `native.drag.px.{background\|foreground}.{left\|right\|middle}`                            |
| `drag`           | `native.drag.desktop.{left\|right\|middle}`                                                |
| `type_text`      | `native.type_text.{ax\|px\|focused}.{background\|foreground}`                              |
| `type_text`      | `native.type_text.desktop`                                                                 |
| `press_key`      | `native.press_key.{ax\|px\|focused}.{background\|foreground}`                              |
| `press_key`      | `native.press_key.desktop`                                                                 |
| `set_value`      | `native.set_value.ax.background`                                                           |
| `scroll`         | `native.scroll.{ax\|px}.{background\|foreground}.{up\|down\|left\|right}.{line\|page}`     |
| `scroll`         | `native.scroll.desktop.{up\|down\|left\|right}.{line\|page}`                               |
| `click` (hover)  | `agent_cursor.move.window`, `native.pointer.move.desktop`                                  |
| `bring_to_front` | `native.window.persistent_foreground`                                                      |

Do not generate every Cartesian product as a fully independent illustration.
For example, all `native.scroll.*` actions share one scroll animation.
Delivery and targeting are composable host-rendered badge chips rather than
theme animations.

## Browser tools

| Public tool | Resolved action key | Use |
| --- | --- | --- |
| `get_browser_state` | `browser.bind` | Bind or refresh a window and list its tabs |
| `browser_prepare` | `browser.prepare` | Prepare a profile or attach an approved browser |
| `browser_cdp` | `browser.cdp` | Send a command to a bound tab |

## Session, recording, cursor, and maintenance variants

| Public tool                | Resolved action keys                                  |
| -------------------------- | ----------------------------------------------------- |
| `start_session`            | `session.start.{implicit\|named}`                     |
| `get_session`              | `session.inspect.one`                                 |
| `list_sessions`            | `session.inspect.list`                                |
| `end_session`              | `session.end`                                         |
| `start_recording`          | `recording.start.trajectory`, `recording.start.video` |
| `stop_recording`           | `recording.stop`                                      |
| `get_recording_state`      | `recording.inspect`                                   |
| `set_agent_cursor` | `agent_cursor.show`, `agent_cursor.hide`, `agent_cursor.configure_motion`, `agent_cursor.set_theme`, `agent_cursor.set_badge` |
| `get_agent_cursor_state`   | `agent_cursor.inspect`                                |
| `check_permissions`        | `permissions.inspect`, `permissions.request`          |
| `health_report`            | `system.health.inspect`                               |
| `get_config`               | `config.inspect`                                      |
| `set_config`               | `config.update`                                       |
| `check_for_update`         | `update.inspect`                                      |

## Platform tools

The [MCP reference](../../../docs/content/docs/cua-driver/reference/mcp-tools/index.mdx)
lists every tool and its platform support. Linux also provides
`parallel_mouse_drag` for concurrent drags. A single `drag` includes the
press, movement and release.

## Icon selection

- Use `get_window_state` for window capture and `get_desktop_state` for full-display capture.
- Internal platform delivery paths such as `cgevent`, `x11_atspi`, `msaa`, and
  `key_events_fg` are result metadata, not public requested actions. They may
  be shown in diagnostics, but should not expand the primary icon catalog.

## Recommended first asset set

Generate these as reusable base glyphs/animations first:

```text
inspect
capture
launch
kill
foreground
click
drag
type_text
press_key
set_value
scroll
hover
navigate
dialog
upload
download
record
session
permissions
settings
health
update
```

Then generate small composable treatments for:

```text
ax
px
desktop
browser
background
foreground
left
right
middle
double
triple
up
down
horizontal
vertical
```

This produces distinct foreground/background click states while keeping the
system small enough to remain coherent as new tools are added.
