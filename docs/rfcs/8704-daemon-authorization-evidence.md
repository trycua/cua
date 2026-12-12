---
title: Read-only daemon authorization evidence over public MCP
authors:
  - daveey
  - injaneity
created: 2026-12-12
last_updated: 2026-12-12
status: review
discussion: https://github.com/trycua/cua/issues/8704
rfc_pr: https://github.com/trycua/cua/pull/9474
implementation: []
supersedes:
superseded_by:
---

# RFC: Read-only daemon authorization evidence over public MCP

## Summary

[David Bloomin's proposal](https://github.com/trycua/cua/issues/8704) asks
whether a stdio MCP client can observe the policy of its serving daemon.
Recommend a namespaced, observation-only method, conditional on the daemon
being able to bind calls to the same runtime and authorization context.
Clients that need proof of action admission must continue to report that
capability as unsupported. This document proposes a contract for review.

## Motivation and current state

The [stdio proxy](../../libs/cua-driver/rust/crates/cua-driver/src/proxy.rs)
holds a control connection open for session cleanup but opens separate IPC
connections for individual calls. A socket name can resolve to another
daemon while the original control connection is alive. A healthy control
connection alone cannot identify the peer answering a call.

[ToolRegistry](../../libs/cua-driver/rust/crates/cua-driver-core/src/tool.rs)
passes a provider ID to the [diagnostic producer](../../libs/cua-driver/rust/crates/cua-driver-core/src/authorization.rs).
Its mode vocabulary, built-in map ID and admin flag are useful. Its configured
mode can differ from the effective context. It reads policy and hashes
separately, collapses hash errors to missing values and includes provider,
adapter and manifest details. [Session status](../../libs/cua-driver/rust/crates/cua-driver-core/src/session_authorization.rs)
also describes aggregate state. Neither supplies a coherent per-caller
generation or executing image identity.

## Goals and non-goals

Give a client fresh, comparable evidence within one live stdio connection.
The query must never prompt, refresh idle time, change policy, mint grants,
touch the desktop or forward arbitrary RPCs. It offers no remote attestation,
host compromise protection, permission decision or action receipt.

## Proposal

### Public operation

After initialization, a client may send
`{"jsonrpc":"2.0","id":1,"method":"cua/authorizationStatus","params":{}}`.
Allow omitted params or an empty object only. Reject null, arrays, duplicate
keys and nonempty objects before dispatch (invalid params, -32602).
Use normal JSON-RPC parse errors for malformed JSON. No tool discovery or
automatic query is required.

The [v1 result schema](8704/evidence.schema.json) is closed at every level.
Check duplicate keys before decoding. Unknown versions, fields, enums or
missing members invalidate the entire result. A future shape needs a new
method or explicit negotiation. Never fall back to standard mode.

- `unsupported` means this implementation cannot represent the contract.
  Treat method-not-found (-32601) the same way.
- `unavailable` means the runtime cannot establish a consistent observation
  now. Treat timeouts, protocol failures, lost connections and identity
  mismatches as unavailable. Neither failure carries partial evidence.
- `observed` describes one instant. Validate both the schema and the semantic
  invariants below. Discard previous evidence on **any** failure.

### Snapshot ownership

Publish an immutable record from the same authorization context used for
admission. Read it once, including mode, parsed inputs, source states,
ceilings, image identity and generation. Evaluate expiry at that instant
without counting the query as activity. Serialize transitions with policy
publication, including time-based transitions. If a coherent read cannot
be made, return unavailable. Never reread files to answer the query.

For each of manifest, managed policy and user policy, absent means no source
selected, unreadable means selected but inaccessible, invalid means rejected
during validation, and valid means accepted by the parser and validator.
Only valid sources have a digest. A selected missing file is unreadable.
Report invalid or unreadable states only if an effective mode and all
enforcement facts are still known. Otherwise return unavailable. A client
requiring valid policy must reject those states.

Report the effective standard, bounded or unrestricted mode, the reviewed
built-in risk map, the administrative unrestricted prohibition and manifest
phase. Only a valid manifest can be active or expired. An absent manifest
is inactive. Reject unrestricted with the prohibition set. A digest cannot
describe a rule's effect. If additional restrictions such as delegated
session ceilings cannot be represented completely, return unsupported.
Never infer that a specific operation is allowed.

### Continuity and the action race

An epoch lasts from stdio initialization to disconnect or loss of the
daemon binding. At control registration establish a private, fresh binding
to that daemon and caller context. Require the serving peer to validate it
on each status and action connection before dispatch. Never reconstruct it
from a socket path, PID or client-supplied session name. A replacement peer
cannot inherit that registration. End the bound epoch on binding loss or
mismatch, cancel outstanding reads and discard late responses. Never rebind
silently. A transport without that guarantee must report unsupported.
Any required change to existing action handling needs separate review before
enabling this method.

Use a fresh random 256-bit runtime nonce per daemon start. Start policy
generation at decimal string "1" and advance monotonically on each effective
change, including source validity, digest, mode, expiry or ceiling changes.
Never wrap or reuse a value, even for A → B → A. Serialize as decimal text
to avoid numeric rounding. Clients discard evidence on reconnect even if
all fields match, on any runtime or executable change and on generation
change. Ignore stale replies from concurrent requests. Query afresh for
each observation.

A reload may occur immediately after the read. Even matching observations
around an action cannot establish which context admitted it. This method
neither pins a generation nor compares it atomically at admission. A
compare-and-refuse protocol or receipt would need a separate decision.

## Security, privacy, and telemetry

Propose a random ephemeral HMAC-SHA-256 key per binding, held only by the
daemon. Return lowercase hex HMACs over an ASCII domain (manifest, managed,
user or executable), a zero byte and the exact bytes validated or loaded.
Whitespace changes therefore count. For the executable, measure the image
backing the running process at launch, before relocation, using a verified
image handle. Reopening a pathname later is insufficient. If the platform
cannot establish that association, report unsupported. Use a separate
runtime domain over the runtime nonce for the public runtime token.

This allows equality tests within a binding and limits offline guessing and
cross-session tracking. It prevents comparison with a published checksum.
Expose no keys, raw hashes, paths, rules, identifiers of users, hosts, apps
or sessions, desktop content, credentials or raw errors. Apply the same
allowlist to failures and logs. Add no telemetry.

## Alternatives considered

A CLI query, tool listing or proxy default cannot identify the enforcing
peer. Forwarding diagnostic JSON exposes extra fields and lacks generations.
A tool is easier to discover but expands the action catalog. A namespaced
method keeps observation opt-in. Declining the addition remains reasonable
if binding or privacy costs outweigh its limited assurance.

## Compatibility and migration

Keep existing clients and servers usable without negotiation or upgrades.
Old servers leave this preflight unsupported. Require identical semantics
on macOS, Windows and Linux, including explicit failure for unavailable
platform evidence. Roll back by disabling client queries. No permission
change or driver release accompanies this review.

## Implementation plan

After a recorded decision, first establish snapshot ownership and prove
peer binding in isolated fixtures. Review platform image measurement and
privacy before exposing the method. Gate each transport on parity with the
same public contract. Keep action-generation assurance separate.

## Test and acceptance plan

The [schema tests](../../.github/scripts/tests/test_rfc_8704.py) check
example results, closed fields, digest presence and failure shapes only.
A future implementation must also demonstrate through public stdio on
each supported platform that:

1. Conflicting proxy defaults yield the daemon's effective mode and actual
   ceilings. Exercise each source state independently and compare against
   the admission context without performing desktop actions.
2. Malformed params never reach the daemon. Legacy methods, incompatible
   responses, unavailable peers and mismatched identities fail closed.
   Inspect results, errors and logs for seeded private values.
3. Replace a socket peer while keeping control open, restart the daemon,
   replace the image and reconnect stdio. No prior evidence survives.
4. Race reloads against queries. Every result matches one published record,
   A → B → A advances twice, and expiry advances without resetting idle time.
   Demonstrate that an action may see a newer record.
5. Compare grants, policy, prompts and desktop activity before and after
   queries. Verify unchanged legacy client behavior.

## Unresolved questions

- Is observation useful enough to justify binding per-call connections,
  or should the project first design atomic admission?
- Are scoped equality tokens sufficient, and can all platforms measure
  the launched image reliably?
- Is the proposed ceiling vocabulary sufficient for the intended clients?
  Should maintainers prefer a discoverable tool?

## Decision record

Pending maintainer review in [#8704](https://github.com/trycua/cua/issues/8704).
Record material feedback, accepted changes, rejected alternatives, residual
risks and disposition there before implementation.
