# Cua Driver MCP tool output format

Every call keeps the standard MCP `ToolResult` envelope:

- `content` contains human-readable text and optional images;
- `structuredContent` contains the machine-readable successful result;
- `isError` distinguishes tool failure from a successful outcome.

Text is diagnostic, not a stable parsing API.

## Action tools

Successful pointer, keyboard, value, and browser-input actions return the
closed shared `ActionResult` in `structuredContent`:

```json
{
  "effect": "unverifiable",
  "route": "global_input",
  "delivery": {"mode": "foreground"},
  "escalation": {"target": "page", "reason": "effect_unconfirmed"}
}
```

Do not parse platform route names, coordinates, targets, or the removed
`verified` bit from text. Use `effect`, `route`, `delivery`, `evidence`, and
`escalation`, then take a fresh snapshot for the task postcondition. See
[Action results](action-result-contract.md).

## Observation and state tools

Observation tools retain their typed tool-specific structured payloads.
`get_window_state`, for example, returns the accessibility outline and element
records in `structuredContent` and can attach a PNG as image content. A
multimodal harness interprets the image; Cua Driver does not OCR it or assign
task meaning.

Rows in `tree_markdown` and `tree_diff` hold text that an app controls (names,
values, descriptions, identifiers, help, placeholders, action names) in double
quotes, escaped as in a JSON string:

```text
- [3] AXButton "Say \"hi\"" (description "Two\nlines") [id="greet" actions=["press"]]
```

A row is always one line, so app text cannot pass for another row or for a line
of a diff. A role is bare unless it holds a character that means something in a
row; then it is quoted too. `tree_escaping: 1` in `structuredContent` says that
rows are written this way. Earlier drivers leave the field out: their rows are
not escaped, `id` and action names are bare, and macOS and Windows print a
description as `(text)`. A `query` matches app text as the app wrote it or as
the row escapes it, but not syntax from before, such as `id=greet`.

A `since` read also returns its changes as structured rows in `tree_changes`:

```json
[
  {"change": "added", "element_index": 4, "row": "[4] AXButton \"Save\""},
  {"change": "removed", "element_index": 7, "row": "[7] AXButton \"Undo\""},
  {"change": "reindexed", "element_index": 5, "last_element_index": 6, "new_element_index": 6}
]
```

`change` is `added`, `changed`, `removed` or `reindexed`. Indices of `removed`
rows, and `element_index` and `last_element_index` of `reindexed`, are those of
the baseline. The list is empty for `no_change`. Programs should read it rather
than parse `tree_diff`.

The `get_window_state` text header repeats the published `snapshot_id`
(`window_id=… pid=… snapshot_id=s…`), so a model whose client shows it only
text content can form `element_token: "<snapshot_id>:N"` from a row `[N]` in
the tree. This includes `full_output:true` and empty trees when a snapshot was
published; observation-only reads without a snapshot omit the field. Programs should
still read `snapshot_id` and `element_token` from `structuredContent`.

On Windows, `get_window_state.elements_complete` is true only when the
unprojected UI Automation walk visited every exposed node without a traversal
bound, timeout, or enumeration failure skipping a node or subtree. Reaching
`max_elements` or `max_depth` exactly at the end of a tree remains complete.
`query` projects the returned Markdown and structured element rows, but does
not make the underlying snapshot incomplete; compare `total_element_count`
with `returned_element_count` to measure that projection. Partial MSAA trees,
unusable UIA trees, and process-root fallbacks remain incomplete because they
cannot prove the exact target window's full UIA tree.
The Windows structured projection omits display-only UIA nodes, so a complete
native walk does not make that projection exhaustive.

`elements` holds addressable rows only. With `tree_format: "elements"` or
`"both"`, `get_window_state` also returns `observations`: the display-only
rows of the same walk (static text, labels, read-only values) with `role`,
`depth`, `label`, `value`, `description`, `help`, `frame` and `parent_index`,
but no `element_index` or `element_token`. No action tool accepts them. A
`query` keeps the observations whose role or one of these texts contains it. The list stops at 500
rows and then carries `observations_truncated: true`. A platform that cannot
observe these rows leaves `observations` out, which means not observed, never
empty. Treat a missing element as absent only when the walk is complete and
`observations` is present and not truncated. Values in
structured rows are verbatim, including bidi marks such as U+200E.

Rows in `elements` and `observations` carry `automation_id` when the platform
reports a stable control id: the UIA `AutomationId` on Windows, `AXIdentifier`
on macOS. It tells apart display-only rows whose text alone does not, such as
several labels in one form. Linux omits it.

Rows in `elements` may also carry `checked` (`true`, `false`, or `"mixed"`) and
`expanded` (`true` or `false`). Both fields are omitted when the platform does
not expose the state or the control is not checkable or expandable; absence
never means `false`. On Linux, `checked` comes from AT-SPI `CHECKED` and
`INDETERMINATE` on `CHECKABLE` controls, `expanded` comes from `EXPANDED` only
when `EXPANDABLE`, and checkboxes no longer copy `CHECKED` into `selected`.
