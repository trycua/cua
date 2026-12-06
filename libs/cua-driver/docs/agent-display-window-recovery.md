# Returning windows from agent displays

On macOS, `set_window_frame` records the original placement of a window before
moving it from a user display to an agent display. Further moves between agent
displays keep that first return location. Windows created on an agent display
have no previous user placement and are not recorded.

`agent_display list` includes a `parked_windows` array for each display. Each
entry contains the window identity, original display UUID and work area,
original frame, agent display id, and last driver-observed frame. No window
titles or application content are stored.

## Removal and recovery

Explicit removal restores recorded windows before dropping the virtual display.
Session end, idle cleanup, and graceful runtime shutdown use the same removal
path. Restoration uses the normal AX position/size writer and confirms its
result against WindowServer. If any restoration cannot be confirmed, removal
returns an error and keeps the display and recovery entries for retry. Session
cleanup failures are retained by the core's fallible cleanup hook.

If the user moved or resized a window after its last driver action, ordinary
removal relinquishes that window instead of undoing the user's change. A move
back to a user display through `set_window_frame` also clears its entry.

Placements are written before moving a window, using an atomic replacement and
a file sync. The journal lives in `window-recovery` under the driver's normal
state directory. Its lock remains held across journal replacements: another
live driver cannot recover or overwrite those placements. A second process
cannot create agent displays until the recovery owner exits.

After a crash, action-runtime startup attempts recovery on a worker thread.
Metadata inspection (`list-tools`, `describe`, `dump-docs`) does not start recovery.
Creating a new agent display retries pending recovery before allocating a
display id. Missing
Accessibility permission or an unverifiable restore retains the journal.
Recovery compares the kernel process start time as well as the pid and window
id; a reused pid is not sufficient to target a window.

The original display is identified by UUID. If it was rearranged, restoration
preserves the window's position relative to its work area. If it is absent,
the frame is clamped into the nearest remaining user display's visible area,
excluding the Dock and menu bar. No remaining user display means recovery
is deferred.

## Scope and remaining decisions

This implements geometry recovery for #9026. It does not recreate Stage Manager
groups, change Spaces, or toggle minimized state. A window that the AX writer
cannot move remains pending. These OS-specific state semantics still need
maintainer agreement and native qualification; the PR should reference rather
than automatically close the entire issue.

After a daemon crash, macOS may already have relocated the window. Recovery
therefore cannot use the normal "last frame still matches" check. It restores
the saved geometry for the surviving process/window identity. Distinguishing
the system's relocation from a person's move while the daemon was down is not
supported by this implementation. WindowServer window ids have no persisted
creation timestamp; process start checks fence pid reuse but do not prove that
an id was never reused within a still-running application.

The new list metadata and crash recovery behavior are proposed for scope review
with the issue owner. They are not an accepted RFC or a claim of native
qualification.

## Validation

The core tests use temporary directories and do not touch desktop state:

```sh
cd libs/cua-driver/rust
cargo test -p cua-driver-core parked_windows --lib
```

The AppKit regression creates a virtual display, moves only the fixture's
window, removes the display, and checks the window frame. It is manual because
changing monitor layout does not belong in a shared desktop test run:

```sh
cargo test -p cua-driver-e2e --test harness_appkit_test \
  harness_appkit_agent_display_removal_restores_window \
  -- --ignored --exact --nocapture --test-threads=1
```

Run it in a disposable macOS desktop with the source-built, TCC-authorized
daemon and the AppKit fixture installed. Before marking the PR ready, also
exercise session expiry, daemon termination/restart, a disconnected original
monitor, Stage Manager, and permission loss. Unit tests of the journal alone
do not establish those native results.
