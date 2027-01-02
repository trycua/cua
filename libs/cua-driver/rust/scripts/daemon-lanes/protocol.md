# Local daemon protocol v1

A session uses the existing local endpoint. One direction carries JSON-RPC
commands. The other carries one ordered sequence of replies and push events.
Pixels live in a private mapping owned by that connection. This is an internal
driver interface. Public MCP clients continue to speak ordinary MCP.

## Opening a session

1. Connect over the Unix domain socket or Windows named pipe. The existing
   listener checks the peer UID or SID. Embedded-host PID checks and history
   executable checks remain separate. A normal session cannot request those
   privileges.
2. Send a newline-terminated session request. Choose one surface for the life
   of the connection. The daemon mints the session ID. It rejects a supplied
   identity, an unsupported version or a malformed grant before handoff.

```json
{"method":"session_begin","args":{"version":1,"surface":{"kind":"live","pid":null,"foreground":false}}}
```

| Surface | Fields | Scope |
| --- | --- | --- |
| live | pid, foreground, allow_foreground?, desktop?, image? | A bound PID exposes only computer. An unbound session starts without a selection. |
| tools | text_only | The policy-filtered MCP registry, including existing metadata and skill methods. |
| cli | none | The same daemon call path with CLI response and ownership rules. |

An optional `allow_foreground: true` permits app and browser activation while
keeping input and capture in background mode. The broader `foreground: true`
also enables foreground input. Both remain subject to the daemon policy.
An optional `desktop: true` admits whole-display registry calls made by name,
such as `get_desktop_state`. Desktop input needs `foreground: true` as well.
Without it, core refuses those calls, including as `run_steps` steps. A daemon
from before this field rejects the session instead of ignoring the field.
An absent field grants nothing, so an earlier client gets no whole-display
access from a newer daemon.
An optional `image` object overrides saved settings for this connection.
It accepts `format` (`png` or `jpeg`) and `quality` (1 to 95).

3. Check the normal daemon acknowledgement. Its result contains
   `session_begin: true`, version 1, the daemon-minted session and a mapping.
   `desktop_grant: true`, on every surface, says that the daemon checks the
   desktop grant of live sessions. Without it, a live client that holds less
   than both `desktop` and `foreground` must close the connection: an older
   daemon would accept the session and let every whole-display call through.
   On Unix, receive the first byte with `recvmsg`. One ASCII space before the
   JSON carries one read-only descriptor with `SCM_RIGHTS`. Send the space,
   rights and entire acknowledgement in the same `sendmsg`. A Linux relay
   reading plain bytes can otherwise stop at the ancillary boundary and
   miss the second write. A short send fails the handshake without repeating
   the rights. The mapping field is `"scm_rights"`.
   A byte relay that strips ancillary data can carry control
   traffic only. On Windows the field is a UUID used to open the read-only
   mapping in the kernel-reported session of the connected named pipe server
   (`Local\` in the same session, `Global\` when the server runs in Session 0,
   or `Session\<id>\` for another Session 1+ daemon). The handle stays local.
   Never forward a mapping to a network peer.
4. Use the existing legacy initialize handshake or modern per-request MCP
   metadata. A daemon that does not answer with version 1 is refused.
   Authentication failures, malformed
   acknowledgements and lost replies never cause a downgrade or an action retry.

## Commands and events

The canonical wire types live in [cua-driver-core](../../crates/cua-driver-core/src/ipc/lanes/mod.rs).
These example lines follow the session acknowledgement.

```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}
{"jsonrpc":"2.0","id":2,"method":"desktop/watch"}
{"jsonrpc":"2.0","id":3,"method":"ping"}
{"jsonrpc":"2.0","id":4,"method":"stop"}
```

Use string or integer IDs, unique among outstanding requests. The handler
checks the JSON-RPC version and correlation key before changing the legacy
initialize state. A single writer assigns contiguous
`q` values starting at 1, in emission order. Match replies by ID. A later
ping can finish before a pending action. One mutation runs at a time.
A second one gets a busy response instead of waiting in an action queue.
The receiver rejects gaps, reuse and truncated records. Control input is
bounded at 1 MiB for the registry and 64 KiB for live programs. Replies
are bounded at 8 MiB. Encoding and copying images run outside the actor.

```json
{"q":2,"reply":{"jsonrpc":"2.0","id":2,"result":{"watching":true}}}
{"q":3,"reply":{"jsonrpc":"2.0","id":3,"result":{}}}
{"q":4,"focus":{"epoch":11,"window":7}}
{"q":5,"windows":{"epoch":11,"modals":[],"popups":[10]}}
{"q":6,"frame":{"s":1,"i":0,"o":64,"n":8294400,"w":1920,"h":1080,"f":"bgra","e":11,"w_id":7,"p":1}}
{"q":7,"interrupted":{"epoch":11,"reason":"structure"}}
```

A native live watch samples existing, authorized display-only observations.
It cannot select a window, start capture, extend a lease or mint an input
view. Use `desktop/unwatch` to stop receiving updates. Focus is limited to
the selected window. Unknown focus, including on Wayland without a source,
is null. The modal and popup sets contain only IDs available to that
backend. A foreign blocking dialog can interrupt without revealing its ID.
A structural change or stream end also produces an interruption. These are
observations, with the last issued view ID as the current epoch and 0
when no view is ready. Do not use an event or image as an input token.

The publisher is the integration point for an event-driven DesktopState
source. The prototype samples camera results and the existing structural
guard. It does not depend on the companion implementation. A future source
can update the same latest-value state and frame channels after checking
the selected target and observation authority.

Stop is either the native `stop` method or the existing
`computer({"stop":true})` call. A matching `notifications/cancelled`
notification uses `params.requestId`. The actor drops the active future
before queuing the interrupted receipt (-32800) and Stop reply. A
notification cancellation suppresses the cancelled reply. A scoped live
session then ends. Stop can prevent further dispatch but cannot undo an
input already delivered. Native calls may finish unwinding, and session
lifecycle transactions finish bookkeeping before another mutation can run.
A stalled control writer is bounded and can cause a disconnect. The design
isolates Stop from pixel transfer and pending actions. It cannot bypass
earlier bytes on a serial control stream or guarantee an OS scheduling time.

## Reading a frame

| JSON | Meaning |
| --- | --- |
| s, i | Monotonic frame sequence, zero-based slot |
| o, n | Payload byte offset from the mapping base, length in bytes |
| w, h | Width and height in pixels |
| f, e | bgra, jpeg, png or h264, and target epoch |
| w_id, p | Window and source sample sequence on a push, outside the descriptor |

Use [Client::connect and Receiver::receive](../../crates/cua-driver-core/src/ipc/lanes/mod.rs).
Keep the reader, writer and optional `FrameReader` separate. Send commands
with `lanes::send`. Dispatch frame descriptors to a bounded worker, then
call [FrameReader::copy_into](../../crates/cua-driver-core/src/ipc/lanes/ring.rs)
with a reusable private byte vector. A false result means a stale or
mismatched generation. Discard that sample. Never replay a tool to fetch
missing pixels. A consumer may fan out validated bytes locally or encode
them for a WebRTC track. Remote authentication, codec negotiation, pacing
and network congestion control belong at that edge.

For example, an adapter can move `client.frames` into a media worker and
pass just the latest descriptor to that worker with a Tokio watch channel.
In the session's receive loop, keep processing receipts and state changes
while the worker is busy.

```rust
match record.message {
    Message::Frame { frame, .. } => {
        latest.send_replace(Some(frame));
    }
    event => handle_control(event),
}
```

The worker can reuse its buffer. Release the watch borrow before copying
so publication never waits for a slow encoder.

```rust
let mut bytes = Vec::new();
while updates.changed().await.is_ok() {
    let next = *updates.borrow_and_update();
    if let Some(frame) = next {
        if reader.copy_into(frame, &mut bytes)? {
            consume(frame, &bytes).await?;
        }
    }
}
```

Discard obsolete epochs on a target switch. The [replay client](probe.rs)
shows the complete handshake and split command, receive and media paths.
It uses a bounded FIFO to count stale descriptors during deliberate pauses.

The ring has eight 8 MiB slots and 64-byte headers. Storage is rounded to
a 64 KiB boundary. The producer sets generation zero before writing, stores
metadata and payload in aligned atomic words, then release-publishes the
sequence. The consumer checks bounds, generation, epoch, dimensions, format
and length, copies with atomic loads and checks the generation again.
Release/acquire fences bracket the copy. There is no reader lock, spin,
acknowledgement or borrowed slice into mutable memory. A full ring overwrites
the oldest slot. Empty, oversized and inconsistent BGRA writes fail before
the slot changes.

- Linux uses an anonymous mode-0600 memfd. The writer seals growth, shrinkage,
  future writes and further seal changes before sharing a read-only descriptor.
  The client verifies access, mode, size and seals. The daemon needs procfs
  and kernel support for the seals.
- macOS opens the two POSIX shared-memory handles under a random private
  name and unlinks it before sizing or writing. An uncatchable crash in
  the short create-to-unlink interval could leave an empty private name.
- Windows uses a random `Local\` mapping created by the daemon with a protected
  DACL that only grants the current user read access on subsequent opens.
  Creation refuses an existing object and the last handle and view release it.
  Same-session clients open `Local\`; cross-session clients (such as Windows
  OpenSSH in Session 0) resolve the daemon's namespace from the kernel-reported
  `GetNamedPipeServerSessionId` (`Global\` for Session 0 or `Session\<id>\` for
  Session 1+) without changing the wire UUID or accepting a path from JSON.

Drop the client, queued reader references and mapping on disconnect.
OS process death closes the dead side's handles. A surviving reader can
retain already delivered bytes until it releases the mapping. Reconnecting
creates a separate identity, sequence and mapping.

## Compatibility and consolidation

The audit started from `dafa3ed31d7c11495f613eb145474296e55cfb38`.
The new session reuses the Unix socket or named pipe, the SDK, the live
actor and the preview subscription. It needs no separate media listener.
Peers from before v1 are not supported.

| Boundary | Change | Limits |
| --- | --- | --- |
| [serve.rs](../../crates/cua-driver/src/serve.rs) | The Unix and Windows listeners now share `authenticated_connection`. The file shrank by 606 lines. | The listeners still obtain different OS credentials. Administrative and trusted calls use the existing service contract. |
| [relay.rs](../../crates/cua-driver-live/src/relay.rs) | One stdio adapter for both surfaces. The v1 path drops the additional control connection, inventory translation and per-call socket. | One-shot JSON lines remain for SDK clients. |
| [lib.rs](../../crates/cua-driver-live/src/lib.rs) and [transport.rs](../../crates/cua-driver-live/src/transport.rs) | One grant binding and actor for native and packed sessions. Commands are read while an action runs. | Direct stdio still requires raw MCP output. |
| [SDK adapter](../../crates/cua-driver-live/src/sdk_adapter.rs) and [core dispatch](../../crates/cua-driver-core/src/server.rs) | Borrow the policy-filtered inventory on admission. Direct dispatch keeps the admitted request and provider together. | Explicit listing still refreshes the dynamic timeout. Providers without a cached inventory can still produce one. |
| [cua-media-protocol](../../../../cua/crates/cua-media-protocol/src/lib.rs) | Match the wire shapes of `TargetEpoch(u64)`, `WindowSessionId(String)` and the unsigned frame sequence. | The separately licensed service protocol includes remote media semantics beyond this local interface. |

Both OS listeners now call one authenticated dispatcher. The CLI, registry
proxy and live proxy negotiate the same session. The daemon borrows its
filtered SDK inventory, validates the call and applies the existing policy,
manifest, pending-permission and owner checks. A stricter client-side policy
can still refuse a call. Direct SDK stdio also borrows the inventory.
Explicit CLI labels retain their previous cross-process namespace. Anonymous
and MCP sessions are cleaned up with their connection.

The SDK currently produces MCP image strings. One media worker removes
base64 before framing, including tool images, resource blobs and interrupted
receipts. The public edge restores the original MCP fields. A stale preview
is skipped. A lost tool image gives an explicit error warning that earlier
actions may have run. New byte producers can publish to the ring directly.

Administrative requests and trusted resumable service calls retain their own
contracts. No additional listener, RPC framework or network transport is
introduced.

See the [state model and counterexamples](../../crates/cua-driver-live/models/daemon_lanes.md)
and [Linux benchmark](README.md).
