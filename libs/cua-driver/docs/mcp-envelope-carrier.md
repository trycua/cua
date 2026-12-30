# Typed Driver envelopes over MCP

This is the wire contract of the [accepted RFC 2512 transport addendum](../../../docs/rfcs/2512-mcp-envelope-carrier.md).
cua-spacesd implements it on its `/mcp` endpoint, on by default;
`CUA_ENV_MCP_ENVELOPES=0` turns it off. The `cua-driver` binary does not serve
it. The receiver is [`cua-driver-sdk`'s](../rust/crates/cua-driver-sdk/src/remote_receiver.rs).

The extension carries the canonical Driver envelopes through an existing MCP
session. It adds no agent tools and opens no port. A request cannot select
permissions, an endpoint path, or an independent trusted session. Do not log raw
action arguments or results.

## Wire contract

`initialize` adds the following capability without changing the ordinary tools:

```json
{
  "capabilities": {
    "experimental": {
      "ai.cua.driver.envelopes": { "version": 1 }
    }
  }
}
```

Clients must verify this exact extension before opening a typed receiver. The
namespaced methods are JSON-RPC requests with acknowledged responses, not
`tools/call` names or cancellation notifications.

| Method                   | Parameters                                  | Result                                                                                 |
| ------------------------ | ------------------------------------------- | -------------------------------------------------------------------------------------- |
| `cua/driver/v1/open`     | `{}`                                        | Existing receiver open result: connection ID, generation, public session, capabilities |
| `cua/driver/v1/exchange` | `connection_id`, `generation`, `envelope`   | Existing `DriverResponseEnvelope`                                                      |
| `cua/driver/v1/cancel`   | `connection_id`, `generation`, `request_id` | `{"ok":true}` after recording cancellation                                             |
| `cua/driver/v1/close`    | `connection_id`, `generation`               | `{"ok":true}` after invalidating the receiver                                          |

IDs and generations are receiver-generated UUIDs, not credentials. Parameters
reject unknown fields. Requests use JSON-RPC 2.0 with string or integer IDs.
An active outer ID must not be reused: ambiguity ends the stream. The receiver
also refuses duplicate inner action IDs without replaying the action.

Malformed parameters return `-32602`. Receiver service failures map to
`-32000 - status`, such as `-32404` for a foreign/missing connection and
`-32409` for a stale generation. Transport saturation returns `-32029`.
Messages contain bounded reasons, not raw request bodies.

## Lifecycle and limits

Each MCP session owns a separate receiver registry. Another session
cannot use its connection IDs. The existing receiver supplies real generations,
deadlines, request ledgers, cancellation, session binding, and permission checks.
There is no action replay or reconnect after a replaced daemon or guest.

Open, cancel, and close do not wait behind pending exchanges. The receiver limits
connections to 64, exchanges to 32, and serialized envelope results to 16 MiB.
Idle receiver entries expire after five minutes without active work.

Deleting the MCP session closes its receivers. Interrupted native effects can
outlive the request: cancellation is not rollback, and unknown completion remains
unknown. Closing the MCP session is not guest resource cleanup.

## Verification

```sh
cd libs/cua-driver/rust && cargo test -p cua-driver-sdk --lib remote_ --locked
cd libs/cua-spacesd && cargo test -p cua-spacesd-server --test mcp_envelope --locked
```
