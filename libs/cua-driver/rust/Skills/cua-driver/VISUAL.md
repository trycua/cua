# Optional visual-region parsing

> **Frozen: no new work.** This capability is in maintenance only. It is not part of the default agent workflow; use it only when the user explicitly asks for visual-region parsing or `jev-use`.

Use `parse_visual_regions` when a current Cua Driver screenshot contains useful
text or icons that accessibility and typed browser state do not expose. The
tool returns model-neutral observations. It does not decide that a region is
interactive, choose an action, or grant permission to act.

This capability is delivered by the separately installed `cua-perception`
extension. It is absent from the default Cua Driver installation. The default
local Driver remains MIT licensed. The extension's ledgers record the
OmniParser detector artifact as AGPL-3.0-only and the PP-OCR detector and
recognizer as Apache-2.0. The packaged ONNX Runtime must
report its exact version, hash, license, and notices. Inspect the exact catalog,
manifest, SBOM, source ledger, model ledger, and built artifact rather than
applying the Driver license to them. Distribution and remote service require the applicable notices, corresponding source/conversion
material, and AGPL network source path.

## Inspect before installing

Never install the extension merely because a parse returned `not_installed`.
Use the signed catalog for this platform from a `cua-perception-v<version>`
GitHub release, downloaded beside its archive, then inspect the exact artifact:

```bash
cua-driver extension inspect cua-perception --catalog <catalog.json>
```

Review its version, target, capabilities, protocol range, worker and model
sizes, hashes, destination, licenses, publisher, and provenance. Installation
must be an explicit caller decision after that review:

```bash
cua-driver extension install cua-perception --catalog <catalog.json>
cua-driver extension status cua-perception
```

Use `cua-driver extension update cua-perception --catalog <catalog.json>` only
after inspecting the proposed replacement. Use
`cua-driver extension remove cua-perception` to remove extension-owned artifacts
when they are not in use.

If `inspect` cannot present authenticated metadata for the exact artifact,
stop. Do not invent an artifact URL, substitute an unsigned archive, or infer
availability from the repository's Latest release.

Installation is never a side effect of Driver startup, capture, parsing, or
update checks. Parsing does not download code or model weights. The extension
is Rust-based and does not install Python. Driver does not request, store, or
forward Jev or any other decision-provider credential.

## Capture, parse, act once, and reobserve

Use one persistent MCP connection or one typed SDK runtime for the stateful
loop. Over the CLI, pass the same explicit `session` label on the capture, the
parse, and the action: an unnamed one-shot CLI call's session ends with that
call, so a later call cannot resolve its `capture_id`. Keep the four stages
separate within the same session:

1. Capture the exact native window with `get_window_state`, or an explicitly
   authorized desktop with `get_desktop_state`. Use a
   native-resolution capture when the extension requires it and retain the
   returned `capture_id`, target, dimensions, and action-coordinate mapping.
2. Call `parse_visual_regions` with that `capture_id` and bounded options. For
   example, request only `text`, set `min_confidence`, and cap `max_regions`.
3. Prefer accessibility or typed browser evidence when it identifies the same
   control. If a pixel action is necessary, construct one complete action
   locally from one region, validate that its bounds and target still match the
   source capture, then dispatch one `click` containing `x`, `y`, the exact
   target, `delivery_mode`, and that same `capture_id`. Never retry a capture
   refusal without `capture_id`. Dispatch at most one action derived from that
   capture.
4. Reobserve after every action attempt, including a timeout, unknown result,
   partial delivery, or suspected no-op. Verify the postcondition from fresh
   state before choosing another action.

Example parse shape:

```json
{
  "capture_id": "capture-from-current-observation",
  "options": {
    "kinds": ["text", "icon"],
    "min_confidence": 0.5,
    "max_regions": 100
  }
}
```

Region rectangles are half-open source-screenshot pixel bounds with a top-left
origin. Do not treat OCR text, an icon label, or an `interactive` hint as proof
that a region is actionable. Do not reuse a region after an action, resize,
move, scroll, navigation, display-layout change, or target-identity change.

## Handle failures by category

- `not_installed`: the optional `cua-perception` extension is absent. Continue with
  accessibility, browser, or caller-owned visual reasoning unless the user has
  chosen to inspect and install the extension.
- `capture_not_found` or `capture_generation_mismatch`: first check that the
  capture and this call passed the same explicit `session` label. Without one,
  every CLI call gets its own short-lived session, so a fresh capture fails the
  same way. With matching labels, take a fresh capture in that session and
  parse that new ID.
- `capture_expired` or `capture_stale`: take a fresh capture and parse that
  new ID.
- `unsupported_target` or `unsupported_platform`: use another observation
  route and preserve the reported limitation.
- `incompatible_protocol` or `artifact_invalid`: stop using the extension;
  inspect its exact installed state before any update or reinstall.
- `worker_launch_failed`, `worker_crashed`, `worker_cancelled`, `timeout`, or
  `inference_failed`: do not act from a partial or old result. Reobserve before
  a bounded retry or fallback.
- `invalid_frame` or `resource_limit_exceeded`: narrow the request or use a
  supported native-resolution capture; never clamp regions or silently change
  coordinates.

The worker parses only the admitted screenshot and bounded options. It does not
own desktop capture, accessibility, browser, input, credential-store, or action
authority.

Parsing a window does not make its pixel input background-safe. Preserve the
platform action ladder and exact `background_unavailable` refusal. Foreground
delivery and desktop input can change focus, workspace, or the system cursor;
use them only when already authorized for the workflow.

An external chooser, including a `jev-use` recipe, receives a bounded table of
opaque action IDs rather than open-ended Driver tool access. The caller keeps
provider setup and credentials outside Driver, validates one returned ID, and
dispatches the complete prebuilt action unchanged. See [Use jev-use with visual
regions](https://cua.ai/docs/cua-driver/guides/visual-regions);
do not add provider SDK logic or credentials to this skill.
