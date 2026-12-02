---
title: Watch-mode pause for browser input on sensitive origins
authors:
  - injaneity
  - mvanhorn
created: 2026-11-30
last_updated: 2026-11-30
status: review
discussion: https://github.com/trycua/cua/issues/3997
rfc_pr: https://github.com/trycua/cua/pull/8914
implementation:
  - https://github.com/trycua/cua/pull/8914
supersedes:
superseded_by:
---

# RFC: Watch-mode pause for browser input on sensitive origins

## Summary

Typed browser input pauses while the tab is on a sensitive origin and the
trusted host reports nobody at the computer. `browser_click`, `browser_type`,
`browser_select`, `browser_pointer`, `browser_navigate` and
`browser_set_input_files` refuse with `browser_watch_mode_presence_required`.
Observation keeps working. Input resumes on its own when the host reports
presence again. The idle clock comes only from the trusted host; with no
presence source, watch mode is off.

## Motivation

Cua can attach to the person's own logged-in browser (`existing_profile`). The
permission plan names "authenticated or sensitive application" as the case
that needs extra intervention
([driver-permission-modes-and-consent-plan.md](../../libs/cua-driver/docs/driver-permission-modes-and-consent-plan.md)).
Session idle eviction ends a whole session, and the bound-input grant lasts up
to eight hours, so nothing pauses input on a mail tab because the person
walked away.

## Goals

- Pause mutating typed browser input on a sensitive origin while the host is
  idle past a fixed bound.
- Let the caller tell a pause from a failure and wait instead of retrying.
- Never let the agent-facing surface set or fake presence.

## Non-goals

- Watching keyboard or mouse input from the driver.
- Gating generic desktop input (`click`, `type_text`) aimed at a browser
  window. The plan's items 1 to 5 cover that.
- A finance origin table. It needs its own reviewed list.

## Terminology

- **Host idle**: time since the trusted host last saw a person at the
  computer, as the host reports it.
- **Sensitive origin**: an http(s) origin whose domain host equals, or is a
  subdomain of, an entry in the closed v1 list.

## Current state

`browser_bound_input` gates the typed browser input tools with a protected
grant bound to the attested tab. A capability manifest can restrict live
origins (`browser_origin_outside_scope`). Neither reacts to host presence.

## Proposal

**Presence source.** `ProtectedConsentProvider` gains
`fn host_idle(&self) -> Option<Duration>`, defaulting to `None`. It is the
same in-process trusted seam the consent UI uses. Ordinary MCP calls, tool
arguments, files and environment variables cannot reach it.

**Origin class.** The v1 list is web mail only: `mail.google.com`,
`outlook.live.com`, `outlook.office.com`, `outlook.office365.com`,
`icloud.com`, `mail.yahoo.com`. Matching is on whole DNS labels of an http(s)
domain host. Lookalikes, `about:`, opaque origins, empty hosts and IP literals
never match.

**Gate.** Each gated tool checks after it takes the tab's mutation lock and
revalidates the binding, immediately before it acts. The check reads the
tab's live top-level document and, for a navigation, the destination. It runs
only once `host_idle` reaches 120 seconds, so a present host, or a host with
no presence source, costs no extra CDP call. The gate applies in every
permission mode and to driver-owned and user-owned browsers alike.

**Refusal.** The tool returns an ordinary browser refusal, not a protocol
error:

```json
{"status": "refused", "refusal": {
  "code": "browser_watch_mode_presence_required",
  "message": "...",
  "detail": {"watch_mode": "paused", "watch_origin": "https://mail.google.com",
             "host_idle_seconds": 600, "resume": "host_presence",
             "retryable": false}}}
```

`watch_origin` is an origin, never a path or query.

## Alternatives considered

- **Driver-side idle detection** (`CGEventSourceSecondsSinceLastEventType`,
  `GetLastInputInfo`, the screensaver D-Bus API). Rejected in the issue
  thread: the driver should not watch input, injected events can reset the
  clock, and Wayland has no general answer.
- **A host heartbeat stored per session.** A pull from the provider is
  simpler, always current, and needs no new channel.
- **Checking at dispatch, before the tool runs.** The origin could change
  while the call waited for the tab's lock, so the check now runs under the
  lock.

## Compatibility and migration

Additive. The refusal code is new, and `host_idle` is a default method, so
existing providers compile unchanged and keep watch mode off. Rollback:
revert, or have the host return `None`.

## Security, privacy, and telemetry

Presence enters only through trusted host code. The refusal carries the
origin, not the URL. Telemetry sees only the fixed refusal code through the
existing reviewed mirror.

## Implementation plan

1. Core gate, origin class, refusal and docs (#8914).
2. Expose `host_idle` on the SDK's `DriverAuthorizationHost`.
3. Report `watch_mode` and `paused_since` in `GetSession`.
4. Manifest `watch_origins` (narrow only) and a reviewed finance list.

## Test and acceptance plan

- Unit: the origin classifier's positive, lookalike and non-web cases, and
  the bound edge.
- Mock CDP: an idle host pauses click, type and navigate after the tab
  reaches mail under the lock, and pauses navigation onto mail; observation
  still works; a present host, no source, an ordinary origin and a lookalike
  all run.

## Unresolved questions

- Should the gate skip unrestricted mode, or driver-launched browsers?
- Should a paused refusal count as session activity (today every admitted
  call does)?
- Is 120 seconds the right bound, and should hosts be able to tune it?

## Decision record

Pending maintainer review.
