---
title: Session-private plain text editing in Cua Driver
authors:
  - obito-t
  - injaneity
created: 2026-12-12
last_updated: 2026-12-12
status: review
discussion: https://github.com/trycua/cua/issues/8998
rfc_pr:
implementation:
  - https://github.com/trycua/cua/issues/8998
supersedes:
superseded_by:
---

# RFC: Session-private plain text editing in Cua Driver

## Motivation and goals

Background keyboard shortcuts share the system clipboard with the person
using the machine. Another copy between a write and a paste can change what
lands in the document. Restoring the pasteboard cannot undo history entries
or synchronization. Give each live driver session an in-memory text slot
that can move a selection between its windows without a native clipboard call.

## Proposal

Use the virtual modifier `session` alone with C, X or V for copy, cut or paste.
Use the same session on each call. For example, after selecting text in one
window and placing the caret in another, call `hotkey` and then `press_key`
with these respective arguments.

```json
{"session":"edit","pid":101,"window_id":21,"keys":["session","c"]}
```

```json
{"session":"edit","pid":202,"window_id":43,"key":"v","modifiers":["session"]}
```

Target the focused control of an exact background window or pass an
element token. Pixel clicks, desktop delivery and foreground activation
cannot identify an existing background selection for this operation.
On macOS the normal prompt and window checks apply. Read the retained
control's plain string value and verify its selected text against its UTF-16
range. Cut and paste replace only that range through AXSelectedText. Check
the same value and range again before writing and verify the resulting
value on the same control. Commit a cut to the slot only after verification.

Windows, X11 and Wayland return `session_clipboard_unsupported` until
their accessibility adapters can provide the same evidence. On macOS
refuse secure fields, ambiguous rich editors and canvases with
`session_clipboard_unsupported_target`. An empty slot, missing selection,
inconsistent range and read-only control have distinct codes
`session_clipboard_empty`, `session_clipboard_no_selection`,
`session_clipboard_invalid_selection` and `session_clipboard_not_editable`.
An identical replacement returns `session_clipboard_no_change`.
After an uncertain write, `session_clipboard_unverified` means the document
may have changed. Inspect it before retrying. AX cannot atomically exclude
simultaneous edits by another actor. Never retry with keys or a menu.

## Compatibility and alternatives

Replacing Cmd/Ctrl shortcuts or menu commands by default would change
existing workflows including image, file and paste-only operations. Those
commands and clipboard_read and clipboard_write continue to use the system
clipboard. No migration is required. Removing the virtual chord support
would leave those paths intact. Clients should check driver support before
using the modifier on older versions.

## Security, privacy and telemetry

The driver resolves the session through its existing transport and runtime
identity. The slot belongs to one live episode and disappears on end or
expiry. The keyboard tools retain their existing authorization checks.
No system clipboard grant is used. Results and debug output omit the text.
The destination app receives the text and normal observations of its
contents, including screenshots and recordings, can still expose it.

## Implementation and acceptance

Test the core transaction, session lifecycle, Unicode offsets, refusal codes
and native shortcut compatibility. On macOS use two background fields,
repeat with a second session, and compare the general pasteboard change
count and contents before and after. Verify unsupported platforms refuse
both tools before native input. Require equivalent coverage for new adapters.

## Unresolved questions and decision record

Should this opt-in modifier be the public interface, and should menu
commands ever opt in? Maintainer decision pending.

## Reproducing the native check

On a disposable Mac with the AppKit fixture built and the candidate daemon
installed with Accessibility permission, run from `libs/cua-driver/rust`:

```sh
CUA_TEST_ALLOW_CLIPBOARD=1 cargo test -p cua-driver-e2e --test harness_appkit_test -- --ignored --exact harness_appkit_session_clipboard --test-threads=1
```

The observer reads pasteboard items and compares their digests and the
change count. It never seeds or restores the pasteboard.
