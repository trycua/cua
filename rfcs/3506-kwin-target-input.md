---
title: Target-addressable KWin input delivery for KDE/Wayland
authors:
  - netbospl
created: 2026-09-01
last_updated: 2026-12-14
status: review
discussion: https://github.com/trycua/cua/issues/3506
rfc_pr: https://github.com/trycua/cua/pull/3507
implementation: https://github.com/trycua/cua/pull/9088
supersedes:
superseded_by:
---

# RFC: Target-addressable KWin input delivery for KDE/Wayland

## Summary : status after #9088 (2026-12-14)

### Seat cleanup and strict recipient isolation (2026-12-15)

Implementation references supplied by @kvnloo in
[the December 15 discussion](https://github.com/trycua/cua/pull/3507#issuecomment-7747137059)
identify the release bypass and Hermes closed-session classifier. Static
inspection of Cua main `65c84a97cd518173aab66e9f4b4189cd1a353f92`
confirms the release behavior below; this is a source snapshot, not a new runtime
qualification of current main.

The current protocol-2 `gateTransition()` intentionally permits a release
unless its press was recorded as dropped. Releases paired with passed presses,
and releases originating before arm, bypass the focus predicate and event
counters. This permits compositor/seat key and modifier cleanup; it is not a
recipient-isolation guarantee. Simply filtering every release is not an
acceptable remedy because it risks stuck-key and modifier-state regressions.

The historical direct-libei/helper/KWin/GTK experiment observed paired releases
on unrelated window B in 10/10 focus-transfer cases across five sessions, with
5/5 same-focus controls. It observed neither release-induced text mutation nor
stuck Shift in subsequent probes after disarm. It did not demonstrate
Driver-generated cross-window releases or harmful release-triggered actions.

The desired acceptance contract remains: **preserve necessary keyboard-state
cleanup without delivering input transitions to an unrelated application**.
Cleanup internal to the compositor and transitions delivered to applications
must be measured separately. Maintainers must decide and document whether a
supported primitive can satisfy both, or explicitly scope the current route as
a seat-cleanup trade-off that does not meet strict recipient isolation. Do not
silently relabel that weaker route exact-target delivery. Qualification must
observe key-down/up at both recipients, seat/modifier settlement, popup and
XWayland interactions, and fail-closed behavior without global fallback.
Native Wayland, independently admitted XWayland and X11 compatibility routes
retain their distinct acceptance scopes. This amendment specifies acceptance,
not a competing backend or production KWin fix.

### Exact-revision Hermes recovery and receiver settlement (2026-12-15)

The [bounded before/after evidence](3506/validation-2026-12-15/README.md)
compares Hermes base `4c286ae7a0dcb86e70a7ad8c23c0f05c89e33ec3` with
#108222 head `c917a87fe6d8b11ef2678f9c83775747990e0d3d`: runtime 12/18 to
18/18, selected upstream regressions 4/15 to 15/15, independent focused
contracts 7/25 to 22/25. These are historical exact-pin selections, not current
main or whole-repository CI. Successful transport recovery does not replay the
uncertain mutation; timeout behavior is preserved. Optional SDK import caching,
failed-recreation loss of structured uncertainty, pre-existing CLI message
classification, rejected-label recovery and rebase integration remain explicit.

Following @recvlab-bench, acceptance must observe both target and sentinel at
caller completion and after a declared settlement interval; retain ordered
receiver events, modifier state, timestamps and reported outcome. Six of twelve
no-fault controls completed mutation 53.44–64.51 ms after caller return, before
the experimental 400 ms boundary. Driver completion is not application receipt;
400 ms is not a universal safety guarantee. Native confirmed-prefix ACK and
persistent operation deduplication remain unverified.

The Driver labels the observed route `global_input`. This evidence demonstrates
no observed recovery-induced alternate mutation request, not global-input-free
delivery, cross-focus recipient isolation or full agent-loop safety. It
complements @riony's #9566 qualification and #8400, and acknowledges @kvnloo's
code-path diagnosis; it does not implement a competing backend. Maintainer
acceptance remains outstanding.

### Verified investigation checkpoint

The [consolidated report and compliance matrix](3506/validation-2026-12-14/README.md)
select reproducible, sanitized evidence with original/published hash mapping.
At current upstream main `35a52b1cc816f6b4f227ada223587ea7f91a4c53`, five
independent KWin 6.6.7 container sessions delivered 10/10 paired releases to B
after press on A, while 5/5 same-focus controls released on A. No release-induced
text mutation or stuck Shift was observed. This is a direct libei/source-helper
boundary experiment, **not Driver-generated paired-release delivery**.

Twelve actual pinned Hermes generic-backend/MCP/published-Driver/KWin/GTK fault
trials and six matched controls establish bounded timeout-unknown/no-automatic-
replay behavior. Terminated transport instead exposed MCP 2.3.0 `Connection
closed` exceptions and required explicit caller restart; manual resubmission
produced `aa` or `wxywxy`. Full agent-loop behavior, partial-prefix interruption,
persistent native deduplication and comprehensive reconnect/restart guarantees
remain unverified. Gate counters are not receiver-confirmed text progress.

These observations qualify the remaining contract; they do not certify it.
Preserve intentional compositor modifier cleanup while requiring that cleanup
not dispatch transitions to an unrelated application. Native Wayland,
independently admitted XWayland and X11 routes remain in scope; no weaker global
fallback is authorized. The historical pre-gate failures below do not describe
the merged implementation. The new matrix distinguishes verified implementation,
source observations, limitations, unsupported capabilities and outstanding tests.


[PR #9088](https://github.com/trycua/cua/pull/9088) merged on 2026-12-02,
incorporating astrovm's #7070 KWin input-gate implementation into upstream.
This is a materially different foreground approach from the failed
activation-plus-global-input prototype documented here. This RFC does not
propose a competing implementation or claim authorship of the merged gate.
It remains in `review` as a proposed safety and acceptance contract for the
existing implementation and any future extensions.

At upstream snapshot `35a52b1cc816f6b4f227ada223587ea7f91a4c53`, the optional
KWin helper protocol 2 gates portal/libei events inside KWin for foreground
window-scoped keyboard and pointer operations. Without the gate, the KWin
raw-input route refuses; raw background input remains unsupported. The gate
is an important step toward delivery-time binding. Neither its merge nor this
RFC constitutes full target-safety or lifecycle certification.

### Remaining acceptance work

- Review final recipient binding, including held-key/button cleanup, popup
  grabs, transients and XWayland interactions; compare the publicly recorded
  open findings in [#8400](https://github.com/trycua/cua/pull/8400) with current
  code and reproduce before claiming a defect or its resolution.
- Verify gate ownership, helper lifecycle, queued input and acknowledgement
  loss, and preservation of partial/unknown outcomes without replay (section 5).
  In particular, distinguish EIS acknowledgement from application receipt.
- Verify the no-global-fallback rule at Driver, SDK and Cua-controlled agent
  boundaries (section 7). Explicit desktop intent is distinct from a refused
  exact-window request. Preserve independently admitted X11/XWayland routes.
- Run the existing helper container suite and focused negative regressions at
  a pinned upstream SHA, then qualify representative live KWin versions and
  applications. The linked 2026-12-14 investigation supplies bounded container
  evidence; canonical real-Plasma qualification remains outstanding.

[PR #7683](https://github.com/trycua/cua/pull/7683) is a small, independent
metadata correction: `bring_to_front` activation does not bind a later
independent input call. Protocol 2 does not make the two-call activation plus
explicit desktop-input sequence target-bound. #7683 neither implements nor
certifies this RFC; it need not wait for its disposition. The current decision
record is [#3506](https://github.com/trycua/cua/issues/3506).

The maintainer is asked to decide whether to retain this RFC as an acceptance
contract or move the remaining requirements to focused follow-up issues.
The historical proposal, experiments and acceptance cases below are retained
for provenance; descriptions of the pre-protocol-2 baseline and deferred
implementation are not assertions about current upstream behavior.

## Historical summary : pre-#9088 feasibility and original proposal

The [maintainer decision of 2026-09-29](https://github.com/trycua/cua/issues/3506#issuecomment-5896356295)
conditionally permits a **foreground-only first increment**, subject to a live
Plasma 6.6 proof. The proof must activate the exact window selected by the
trusted identity adapter from #3336, confirm that it is active closely enough
to guard a bounded portal input burst, and refuse input when confirmation fails.
The recording and exact API calls belong on #3507. This RFC remains `review`.
The requested Plasma 6.6 proof is now supplied, but its target-safety result is
negative and therefore does not satisfy the acceptance condition for enabling
foreground input.

The [Plasma/KWin 6.6.4 experiment](3506/plasma-6.6-proof.md) ran in an isolated
QEMU virtual machine with KVM acceleration, booted from a Kubuntu 26.04 live
ISO (4 vCPUs, 8 GiB RAM), not in Docker. It reproduced wrong-window delivery
after confirmation during a forced focus takeover. The report records the
API calls, identity bridge, operation journals, and reproduction procedure.
The recording is included with the RFC at
[`3506/evidence/plasma-6.6.4-AB.webm`](3506/evidence/plasma-6.6.4-AB.webm)
and is available on the PR branch.
It covers operations 1–6 only; no video shows the postcheck counterexample.
A focus check does not establish atomic target-bound delivery. Any accepted
foreground increment must describe its measured timing and residual focus race
honestly.
AX actions and exact background refusals remain unchanged. Target-addressable
background input is deferred until a supported primitive exists. #4034 is a
separate KDE recording/release dependency decision.

The same 6.6.4 guest run also partially exercises the
[at-most-once/replay concern raised in review](https://github.com/trycua/cua/pull/3507#issuecomment-5804705353).
Operation 9 delivered one key pair to A, deliberately lost the worker reply,
returned `unknown`, and then refused reuse of that operation number in the
parent exclusive ledger. That is evidence for truthful unknown/no-retry
handling at this boundary, but it is **not** the full requested replay proof:
daemon-wide deduplication, replay protection across a newly constructed
Driver/private connection, outer SDK acknowledgement loss, and the complete
reconnect/re-resolve -> no second emission -> fresh-sequence path remain unproven.

The [live KWin 6.7.5 host experiment](3506/host-6.7.5-result.md) exercised exact
same-process selection, supported scripting activation, worker-side confirmation,
normal Driver admission, real portal/libei input, refusal and no-replay cases.
It **observed wrong-window delivery to sentinel B after confirming A** in the
post-check focus-takeover case. The separately applied prototype therefore
does not justify production enablement. The genuine recording has a separate
limitation: both composed panes show A rather than simultaneous A/B coverage.
Neither this different-version evidence nor a successful ordinary burst implies
maintainer acceptance or unblocks #3972/#1982.

The original, stronger target-bound design retained below would add a trusted
KWin-side target-input capability that lets Cua Driver bind
pointer and keyboard delivery to one freshly verified KDE/KWin window while
preserving the Driver's existing per-action permission, policy, resource, and
lifecycle admission. Before dispatch, failure to establish these invariants
requires a structured refusal. Once dispatch may have begun, lost transport or
acknowledgement requires a partial/unknown result that preserves any acknowledged
progress. The operation must never be replayed, including after reconnect or
target re-resolution, and must never fall back to global portal/libei input.

That deferred target-bound design is gated on two proofs before product
implementation:

1. Plasma 6/KWin must expose a supported integration point that can bind the
   mutation itself to an exact target rather than merely activate a window; and
2. the mutation path must be owned by the Driver integration so cached or
   ambient compositor transport cannot bypass normal per-action Driver policy.

Per the accepted Hyprland compositor-input design in #3550/#3551, this RFC does
not require a second KWin-specific approval mode, per-window consent prompt, or
standalone signer. Same-desktop-account transport follows the project's
trusted-local model and is not claimed to sandbox hostile same-user native code.

If the target-binding or Driver-owned policy path cannot be established with
supported KWin/desktop APIs, exact target-addressed input remains refused.
The narrower foreground feasibility review does not depend on finding a
background primitive, but still requires normal Driver admission and its own
live evidence before acceptance or production implementation.

### Scope of the conditional foreground increment

- **Common requirements:** trusted exact identity, normal per-action admission,
  generation/lifecycle invalidation, bounded work, truthful delivery results,
  and at-most-once dispatch apply to both designs.
- **Foreground-only candidate:** activation and confirmation may guard an
  explicitly selected foreground portal path only if the live proof supports
  it and the maintainer records acceptance. Failure never switches to an
  unguarded portal/libei path. Selecting an exact/background KWin route never
  downgrades to the foreground candidate.
- **Deferred exact-target design:** the delivery-time target binding, certified
  surface-tree isolation, target-bound cleanup, and mutation transport in the
  numbered proposal below remain requirements for that stronger capability.
  They are not claims about what scripting plus portal input provides.

For either path, a failure is an input refusal only when zero input dispatch is
known. Report activation/focus changes separately even if no input was sent.
Once input may have started, preserve partial/unknown delivery and never replay.
An operation whose focus-loss or held-state cleanup behavior cannot meet its
accepted contract stays disabled. A keyboard canary does not certify pointer,
drag, hotkey, or multi-frame typing support.

## Motivation

At the pre-protocol-2 baseline, Cua Driver already had partial KDE/KWin
integration for window discovery and identity. The then-current in-process KWin effect exports a read-only Cua-owned D-Bus
service. It reports helper-issued opaque tokens associated with live KWin
windows, PID, geometry, active/minimized state, and stacking order. The Rust
adapter verifies that the service owner is the running `kwin_wayland` process,
checks same-user ownership, requires protocol version 1, and correlates KWin
identity with AT-SPI.

The remaining delivery problem is separate from discovery. XDG
Desktop Portal/libei input is focus-bound: the event reaches whichever surface
is focused when KWin processes it. An implementation that activates a target,
checks focus, and then emits global libei input has a TOCTOU race. Focus may
change after verification but before an irreversible click or key is processed;
a later read-back cannot undo an event delivered to the wrong application.

There is also a policy-path problem. The compositor-specific mutation transport
must not become an alternate path that skips the Driver's normal per-action
permission, manifest, managed/user policy, resource, and lifecycle checks.
Verifying that the helper belongs to KWin proves server identity; it does not
prove that a mutation request passed through Driver admission.

Exact target-addressed KDE input therefore needs both target binding and a
Driver-owned mutation path. The safety claim is stronger than "the intended
window was focused shortly before
input": the compositor-side path must associate each accepted event with the
exact verified target and current helper/KWin generation, while the Driver
performs normal action admission before dispatch. Under the accepted trusted-
local desktop-account model, this is not a promise to isolate against arbitrary
hostile native code running as the same desktop user.

## Goals

- Record and review the completed Plasma 6.6 foreground feasibility proof.
  Its negative target-safety result does not establish acceptance or unblock
  #3972 and #1982.
- Distinguish guarded foreground delivery from deferred exact/background input
  in routing, evidence, and capability reporting.
- Define a KWin target-input contract that binds a short-lived input transaction
  to one exact verified window identity.
- Preserve and extend the current trusted helper-owner, PID, UID, window-token,
  and AT-SPI correlation checks.
- Preserve normal Cua Driver per-action admission, including `standard`,
  `bounded`, and explicitly acknowledged `unrestricted` modes plus applicable
  manifests and managed/user policy.
- Prevent compositor-specific mutation transport from bypassing Driver policy
  merely because a cached connection or session-bus endpoint exists.
- Route supported KDE pointer and keyboard mutations only through a proven
  target-bound contract.
- Guarantee that a selected KWin target never falls through to global
  portal/libei delivery when target-bound dispatch is unavailable or unsafe.
- Guarantee at-most-once mutation across transport/acknowledgement failure,
  with operation identity independent of target identity and truthful
  partial/unknown results after dispatch may have begun.
- Preserve read-only discovery compatibility for existing v1 drivers/helpers
  during capability rollout.
- Expose precise capability and refusal information through doctor/health
  reporting.
- Reuse the same KWin routing for existing-profile browser setup so browser
  setup cannot bypass the target-bound safety boundary.
- Prove failure isolation with tests that observe target state, policy outcomes,
  generation changes, and absence of leaked global input.

## Non-goals

- This RFC does not make generic Wayland background input safe.
- This RFC does not claim equivalent target-addressable semantics for GNOME,
  wlroots, X11, Windows, or macOS.
- This RFC does not enable raw background delivery to arbitrary unfocused
  Wayland surfaces when the compositor cannot prove exact targeting.
- This RFC does not replace semantic AT-SPI actions where those actions already
  provide a stronger target-scoped operation.
- This RFC does not treat focus restoration alone as proof that input was
  delivered safely.
- This RFC does not approve private or unstable KWin internals merely because a
  prototype can call them.
- This RFC does not introduce a second KWin-specific permission mode, mandatory
  per-window approval UI, signer, or same-user sandbox beyond the existing
  Driver policy and trusted-local threat model.

## Terminology

**KWin target token**
: A helper-issued opaque token associated with a live KWin window identity. In
the current helper it is allocated from the window's KWin `internalId()` and
is valid only within the lifetime/generation in which it was issued.

**Helper generation**
: An identity that changes whenever a token or mutation transport binding from
an earlier helper/KWin instance could become stale. A captured D-Bus unique
service owner may be part of this proof, or the protocol may expose an
explicit epoch. The chosen representation must survive review and tests for
helper/KWin restart and PID/token reuse.

**Action admission**
: Cua Driver's existing permission, manifest/policy, resource, and lifecycle
decision, repeated for every action before backend mutation. It is not a
compositor-specific per-window human approval grant.

**Mutation authority**
: The live Driver-integrated ability to invoke the KWin mutation transport for
an admitted action. It is bound to the current transport/helper generation
and target transaction. It prevents accidental or architectural bypass of the
Driver path; it is not claimed to sandbox hostile same-user native code.

**Target-bound input**
: Input delivery for which the compositor-side contract associates the mutation
with one exact verified target identity rather than with whichever surface
happens to hold focus at processing time.

**Global input**
: Focus-bound input injection, including ordinary portal/libei delivery, where
the event is not contractually associated with the Cua-selected target.

**Structured refusal**
: A typed failure for an operation known not to have dispatched any input when
identity, policy admission, capability, generation, or target-delivery
invariants cannot be proven. It must not erase possible or acknowledged
delivery from an earlier attempt or frame of the same operation.

**Operation identity**
: A private mutation-connection identity plus a strictly increasing operation
sequence, bound to the admitted action, exact target, and helper generation.
Re-resolving the same target does not create permission to replay an action.

**Acknowledged progress**
: Helper-confirmed dispatch of a prefix of an operation, expressed in defined
units such as frames or characters. Receipt of a request is not dispatch
acknowledgement, and dispatched input is not proof of application effect.

## Historical baseline : before #9088

This section records the protocol-1 baseline used to formulate the original
proposal; see the current status above for the merged protocol-2 gate.

The repository contained `libs/cua-driver/kwin-target-helper`, an optional KWin 6
effect loaded in the `kwin_wayland` process, and the Rust adapter at
`libs/cua-driver/rust/crates/platform-linux/src/wayland/kwin_helper.rs`.

The helper's current contract is deliberately small:

```text
D-Bus name:   org.cua.KWinTarget
Object path:  /org/cua/KWinTarget
Interface:    org.cua.KWinTarget
GetVersion() -> 1
GetWindows() -> JSON window snapshot
```

Important current properties are:

- protocol v1 is read-only;
- the helper creates opaque numeric tokens for live KWin window identities;
- the helper does not expose activation or input mutation methods;
- the Rust adapter verifies the helper D-Bus owner, KWin process identity and
  UID, and currently accepts the helper only when `GetVersion() == 1`;
- `available()` for KWin raw input remains false;
- the focused-window mutation wrapper refuses;
- portal/libei input remains focus-bound and carries no KWin target identity.

That strict `GetVersion() == 1` check matters for migration: a simple helper
upgrade from version 1 to version 2 would cause existing v1 drivers to reject
the helper entirely, including read-only discovery. A capability rollout must
therefore avoid describing such a bump as automatically additive.

## Proposal

The numbered sections retain the original deferred exact-target design and
serve as proposed acceptance requirements, not a mandate to replace #9088. The conditional
foreground scope above and its linked proof procedure govern the first
feasibility increment; no supported background primitive is presumed to exist.

### 1. Feasibility gate: supported KWin target-binding primitive

Before implementation changes product behavior, the RFC must identify and
validate a supported Plasma 6/KWin extension point that can associate an input
mutation with one exact `KWin::Window` (or an equivalent stable compositor
object) at delivery time.

The proof must demonstrate that the primitive is stronger than:

```text
activate(window) -> global input
```

A KWin API that only activates a window, changes focus, or emits compositor-wide
input does not satisfy this RFC. A private/unstable symbol that cannot be
supported across the documented KWin/Qt ABI policy also does not satisfy the
production contract without an explicit maintainer decision.

The feasibility spike should be reviewable evidence, not shipped capability. If
no supported target-binding primitive exists, the disposition is to keep raw KDE
input refused and, if useful, pursue an upstream KWin API rather than weaken the
safety invariant.

### 2. Policy/transport gate: do not create an ambient Driver bypass

The current read-only D-Bus service may remain discoverable on the session bus.
Adding mutation must not create a compositor endpoint that the normal Driver
path can use without repeating action admission, or that a cached connection can
treat as authority for later actions.

For every mutation, the Driver must apply its existing permission, manifest,
managed/user policy, resource, and lifecycle checks before dispatch. The
transport design must then bind the admitted operation to the current
helper/KWin generation and exact target transaction.

Consistent with #3550/#3551:

- `standard` and explicitly acknowledged `unrestricted` use the existing
  Driver rules;
- `bounded` requires the applicable approved manifest;
- applicable managed/user policy remains binding;
- compatibility qualification is not a second permission system; and
- the same-desktop-account transport is trusted-local, not a sandbox against
  arbitrary hostile native code running as that account.

A separate per-window approval panel, signer, or KWin-specific permission mode
is therefore not required merely because the backend is compositor-specific.
If maintainers choose an additional KWin desktop consent mechanism for platform
reasons, it must compose with rather than replace normal Driver admission.

The helper/transport must stop further dispatch when the target, generation,
requested capability, or Driver admission is stale, denied, missing, or no
longer valid. The result must retain prior delivery and uncertainty according
to section 5; failing closed does not turn an in-flight action into a refusal.

### 3. Contract ownership and compatibility

Keep the current service namespace unless review finds a reason to split the
mutation surface:

```text
D-Bus name:   org.cua.KWinTarget
Object path:  /org/cua/KWinTarget
Interface:    org.cua.KWinTarget
```

Because existing drivers require `GetVersion() == 1`, the preferred additive
shape is to treat the current value as a wire-compatibility major and negotiate
new behavior separately, for example with an optional method such as:

```text
GetVersion()      -> 1
GetCapabilities() -> named/typed capabilities
```

A v1 driver would continue to call only `GetVersion()` and `GetWindows()` and
would therefore retain read-only discovery. A new driver talking to an old v1
helper would observe no target-input capabilities and keep raw input refused.

The final capability encoding may differ, but it must distinguish at least:

- identity/discovery;
- target activation, if separately meaningful;
- target-bound pointer input;
- target-bound keyboard input.

If implementation needs a wire-incompatible protocol change, it must use an
explicit migration strategy such as a parallel interface/path or dual-version
support. A bare `GetVersion(): 1 -> 2` change is not considered additive because
current v1 drivers reject non-1 helpers.

A helper that only implements the current `GetVersion()` and `GetWindows()` must
never be reported as mutation-capable.

Before choosing the D-Bus/interface shape, specify operation identity, sequence
consumption, duplicate handling, acknowledgement boundaries, and disconnect
ownership as part of the mutation contract in section 5. Capability negotiation
must establish that contract as well as the input kind. Target generation alone
cannot prevent a second delivery to the same still-valid target.

### 4. Target identity and generation

A target-input transaction is opened only from a fresh snapshot that resolves
exactly one target using a tuple equivalent to:

```text
(pid, kwin_token, helper_generation)
```

The exact wire representation is implementation-defined, but these properties
are required:

- the token is opaque to callers;
- PID ownership is verified and cannot be substituted by title/app-id lookup;
- the generation changes whenever an old token could become stale after helper
  reload, KWin restart, or other identity reset;
- the mutation transport binding is tied to the compatible live generation;
- the target is revalidated immediately before each irreversible mutation or
  input frame;
- screenshot-derived coordinates are bound to the target geometry/capture
  state and checked at dispatch; a moved or resized window must not silently
  reinterpret old coordinates, even when its identity is unchanged;
- hit-testing remains within a certified surface tree for the selected target.
  Popup, modal, and subsurface roles require explicit compatibility evidence;
  refuse an uncertified role rather than routing input to a popup or another
  top-level surface;
- duplicate or ambiguous identities refuse rather than selecting a best match.

The existing helper-owner/session/UID checks remain mandatory. The implementation
must not assume the monotonic numeric token alone is globally unique or durable.

Reuse the shared
[coordinate contract](3550-hyprland-isolated-input.md#target-identity-and-coordinates):
convert from the actual capture's crop, scale, and transform to declared
surface-local coordinates, and validate geometry at dispatch. Reject non-finite,
out-of-bounds, or stale coordinates instead of clamping or treating them as
desktop coordinates. A new action after staleness requires a fresh capture;
this does not authorize replay of an uncertain action.

### 5. Target-input transaction

The Rust adapter gains a target-input transaction abstraction conceptually like:

```rust
with_target_input(pid, token, generation, admission, operation_id, |target| {
    // bounded pointer/keyboard operations
})
```

The concrete API does not need to match this signature. Opening the transaction
must:

1. run normal Driver action admission for the requested operation;
2. obtain a fresh KWin snapshot;
3. resolve exactly one verified target;
4. validate the live helper/KWin generation;
5. negotiate the required target-input capability;
6. bind a fresh operation identity to the private mutation connection, admitted
   action, target identity, generation, and applicable coordinate state; and
7. reject stale, ambiguous, missing, policy-denied, or unsupported targets
   before mutation.

During the transaction, the KWin-side path must ensure that delivery remains
associated with the bound target. If the invariant cannot be maintained across
multi-frame operations such as drag or type sequences, stop before the next
unsafe frame and cancel queued work. Report refusal only if zero dispatch is
known; otherwise preserve acknowledged progress and any uncertain remainder.

The implementation may internally activate the target when required by KWin,
but activation is not the safety guarantee. The guarantee is that each accepted
event is associated with the bound target and current generation at delivery
time, after the Driver has admitted the action. A dispatched event cannot be
undone by a later failure, cancellation, or loss of acknowledgement.

#### Scheduling and lifecycle invalidation

Follow the shared
[scheduling and cancellation baseline](3550-hyprland-isolated-input.md#scheduling-replay-and-cancellation):
bound payloads, queue depth, parsing work, action duration, and cancellation work.
Drag and typing must yield between bounded compositor event-loop steps; no
blocking input loop may prevent KWin from processing cancellation or user input.
Publish and test these limits before enabling mutation.

Order operations per connection and reject conflicting mutations across
connections, including operations on windows sharing a Wayland client when
their input state cannot be isolated. Increasing sequences prevent replay;
they do not by themselves prevent interleaved gestures or held-key conflicts.
Cancellation is idempotent and owner-scoped: one Driver runtime cannot cancel
another runtime's work.

Close admission and invalidate queued/active transactions on expiry, owner
disconnect or runtime/session termination, target destruction, user interaction
with the target client, keymap change, screen lock, DPMS-off, session switch,
helper disable/unload, or compositor restart. Observe these transitions even
when lock/unlock or off/on occurs between dispatch steps; a later matching
snapshot must not revive revoked authority. Geometry changes abort affected
gestures without recomputing a path. Apply section 5's partial/unknown result
and target-bound cleanup rules. Operation-owned synthetic held-key/button state
must be cleared in helper/compositor-owned state without emitting cleanup input
to a replacement or unrelated surface. If the original target is gone, discard
target-specific operation state rather than sending a release to another target.
An operation that cannot guarantee this held-state cleanup invariant must remain
unsupported and refuse before dispatch.

Qualify cancellation through each exposed Driver transport separately. A
queued public stop request is not evidence of immediate cancellation; report
measured stop latency and compositor stalls without claiming that Stop undoes
delivery.

#### Operation identity and replay ownership

Import the at-most-once invariant from the accepted
[Hyprland scheduling and replay contract](3550-hyprland-isolated-input.md#scheduling-replay-and-cancellation):

> Before dispatch, failure may be a refusal. After dispatch may have begun,
> transport loss or missing acknowledgement is partial/unknown and must never
> authorize replay.

The transport must provide these properties regardless of its wire shape:

- Each private connection has a non-reused identity. Operation sequences are
  strictly increasing within it, including across fresh target selections;
  `(pid, token, generation)` is not an operation identity. Sequence exhaustion
  closes admission rather than wrapping or resetting the counter.
- The helper atomically validates and consumes a sequence before any event can
  be emitted. Repeated, lower, or concurrently duplicated sequences cannot
  dispatch again. The consumed high-water mark survives target re-resolution
  and result-cache eviction for the connection lifetime. A multi-frame protocol
  must also reject duplicate frames without resending an acknowledged prefix.
- The default duplicate response is a typed replay refusal for the duplicate
  attempt. It does not establish zero delivery for the original operation.
  A bounded cache may return the original final result only if it proves the
  same operation/payload binding and performs no dispatch; cache misses never
  authorize execution. Private request data must not be persisted for replay.
- The Driver records that dispatch may have begun before handing a mutation to
  the transport. A failed send, timeout, D-Bus disconnect, or helper death cannot
  prove non-delivery unless the transport provides a definitive zero-dispatch
  result. Neither the Driver nor its adapter may automatically retry, resume,
  or reissue an uncertain operation under a fresh sequence or connection.
- Reconnect creates a fresh connection identity and repeats helper/generation
  verification. Old operation identities are invalid on the new connection.
  The Driver retains the old operation's terminal partial/unknown outcome;
  reconnect, helper restart, and target re-resolution do not enqueue its
  payload or remaining frames. Driver restart likewise must not restore pending
  mutations as replayable work.
- A genuinely new action may proceed only after fresh common admission,
  capability/identity/generation checks, and new application observation, with
  a fresh operation identity. Passing those checks is not permission to relabel
  an automatic retry of the uncertain action as new work.

The helper owns duplicate suppression on its live connection; the Driver owns
the prohibition on replay across connection/generation changes. Public result
mapping and callers must retain that prohibition rather than treating an
ordinary transport error as a retry instruction. Any optional result lookup is
read-only and must not dispatch input.

#### Results and acknowledgement boundaries

Keep transport receipt, compositor dispatch, and observed application effect
separate. Retain cumulative, monotonic acknowledged progress in defined units,
and track possible additional delivery independently. Acknowledgement of frame
or character N proves that prefix was dispatched; it does not prove N+1 never
landed. Stop queued/unsent work on failure and mark any unacknowledged in-flight
remainder unknown, even if the helper disappears immediately after a progress
acknowledgement.

| Known state                                                                   | Required result                                                                                                                                            |
| ----------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Rejected before dispatch, with definitive zero-delivery evidence              | Structured refusal; no delivery/effect evidence.                                                                                                           |
| Final dispatch acknowledgement received for the complete operation            | Report dispatch separately from independently verified application effect.                                                                                 |
| Prefix acknowledged and final stop acknowledgement proves no further dispatch | Partial result with the acknowledged count and known undelivered remainder.                                                                                |
| Dispatch may have begun and final acknowledgement is missing                  | Unknown delivery; retain any acknowledged prefix as partial progress and the unacknowledged remainder as unknown. Never infer zero delivery or completion. |

Map these facts into the shared
[action-result contract](../libs/cua-driver/docs/action-result-contract.md).
Before any KWin operation is enabled, its public machine-readable result must
represent these facts independently when they apply:

1. delivery mode/route;
2. acknowledged progress, including a `delivered_count` or equivalent prefix;
3. whether additional unacknowledged delivery may have occurred; and
4. the terminal interruption cause, such as cancellation, target/generation
   loss, capability loss, or transport loss.

The concrete shared-schema field names remain a contract-review decision, but
the mapping must be lossless. `partial` retains acknowledged progress when it
is known; `unverifiable` may express uncertainty when no delivered count is
known. Dispatch acknowledgement alone does not justify `confirmed`. The
current public `ActionDelivery` cannot independently encode an unknown
remainder alongside `delivered_count`, and the current result contract reserves
`error` for refusals. Do not discard either uncertainty or interruption cause
to fit those existing fields, and do not overload a refusal-only field for an
operation that may already have dispatched. A reviewed shared-schema mapping or
extension with Rust/Python/TypeScript/CLI/MCP parity coverage is required for
every outcome an operation can produce before that operation is enabled,
including a lost final reply for a click or key press. Prose-only `summary` is
not a machine-readable substitute.

Target loss, generation change, capability loss, and cancellation after dispatch
must not collapse into an ordinary `target_identity_stale` refusal. Keep their
cause separate from the delivery outcome. Cancellation/cleanup cannot undo a
click or text already delivered, and must release only operation-owned held
state through the target-bound or internal cleanup contract above, never through
global input or a replacement target. Partial or unknown operations and their
remaining frames are never automatically replayed.

### 6. Supported operations

Only operations proven to satisfy the same Driver-admission and target-binding
contract may be enabled:

- click / pointer button actions;
- pointer movement required by click and drag;
- scroll;
- drag;
- text typing;
- individual key presses;
- hotkeys.

Capability negotiation may expose pointer and keyboard support separately.
Operations that cannot satisfy the invariant remain structured refusals even if
another KWin/global mutation mechanism exists.

### 7. No-global-fallback rule

The key delivery rule is:

> After cua-driver selects the trusted KWin target route for an operation, any
> inability to prove or maintain Driver admission, generation validity, and
> target-bound delivery MUST stop further dispatch. Return a structured refusal
> only when zero dispatch is known; otherwise preserve partial/unknown delivery
> under section 5. The operation MUST NOT be replayed or fall back to global
> portal/libei input.

This includes policy denial, capability loss, helper restart, target closure,
generation change, ambiguous identity, unsupported input kinds, or any
focus/user-interaction transition that the target-bound primitive cannot handle
safely.

This rule also applies across Cua-controlled SDK and agent/tool orchestration:
an exact-target request must not be silently reconstructed as activation of
that target followed by desktop-scoped input when target input is unsupported,
refused, partial, or unknown. Separate calls do not bind delivery to the target.
Explicit user intent to send desktop-scoped input is distinct from an automatic
fallback to satisfy a target-scoped request. Preserve activation as a separate
side effect even if subsequent input is refused, and preserve partial/unknown
delivery without replay. This does not constrain independent third-party callers.

Representative pre-dispatch refusal categories include `target_input_unavailable`,
`target_identity_stale`, and an existing/common policy-denial result; final
names should follow the current typed driver error taxonomy.

### 8. libei relationship

The existing global `libei.rs` worker carries pointer/keyboard commands but no
KWin target identity. EIS focus-bound delivery does not by itself establish
exact-target association.

Portal/libei remains valid for compositors and operations where its documented
semantics match the accepted contract. It may also remain valid for explicitly
global operations outside this RFC.

If the accepted KDE design retains libei/EIS, the implementation must prove that
KWin binds the admitted operation to the exact target _before delivery_.
Pre/post focus checks and post-event read-back are insufficient. Any portal or
desktop authorization used by that lower-level transport is additive platform
plumbing, not a replacement for normal Driver action admission.

### 9. Browser existing-profile setup

The browser setup path has compositor-specific foreground routing that can differ
from the general Wayland path. KDE existing-profile setup must use the same
accepted KWin policy/target transaction, directly or through common
Wayland routing, rather than bypassing it through a GNOME-oriented helper or a
global input fallback.

This keeps browser routing, exact target identity, generation, reconnect, and
mutation under one safety boundary, including the same operation identity,
partial/unknown results, and no-replay rule. Related broader browser work is
tracked in #2283.

### 10. Doctor and health reporting

Health output must distinguish discovery, policy/transport readiness, and
mutation capability. Representative states are:

```text
KWin identity adapter: available
KWin target input: unavailable (helper is read-only)
```

```text
KWin identity adapter: available
KWin target input: blocked (Driver policy denied or mutation transport unavailable)
```

and, only after all gates pass:

```text
KWin identity adapter: available
KWin target input: pointer and keyboard target-bound delivery available
Wayland backend: KDE/KWin target-addressable foreground dispatch available
```

Doctor should distinguish at least:

1. helper absent;
2. helper present but read-only;
3. incompatible wire version;
4. helper missing required target-input capability;
5. Driver policy denial or mutation-transport unavailability;
6. target identity ambiguous or stale;
7. helper/KWin generation mismatch; and
8. target-bound transaction unavailable for the requested operation.

The platform support documentation remains experimental until the live acceptance
evidence in this RFC is recorded.

## Alternatives considered

### Activate then use global portal/libei

Rejected as exact target-bound delivery or as a fallback. Focus can change after
activation or verification and before compositor-side delivery. Post-event
checks cannot undo an event delivered to
another application. The 2026-09-29 decision separately permits investigating
a guarded, foreground-only first increment; acceptance requires the requested
recording, API calls, timing/failure evidence, and a recorded maintainer decision.
The [independent Plasma 6.6.6 report](3506/plasma-6.6-proof.md#external-corroborating-report-plasma-666)
illustrates the same hazard across separate orchestration calls, not a safe
substitute for target-bound delivery.

### Recheck focus before every libei command or add sleeps

Rejected as proof of atomic target binding. This narrows a timing window but
does not remove it. Measure the foreground candidate's actual check-to-dispatch
gap and focus-change behavior; sleeps are not an acceptance oracle.

### Expose target mutation directly on the session bus to same-UID callers

Rejected as the default integration shape. Same-UID transport is acceptable
inside the project's trusted-local desktop-account threat model, but a raw
ambient mutation endpoint would not prove that a request passed through normal
Driver action admission or belongs to the current Driver-controlled operation.
The transport should preserve Driver ownership and generation/target binding
without claiming isolation from arbitrary hostile same-user native code.

### Trust D-Bus sender PID, process name, or executable path

Rejected as a substitute for Driver action admission. These may contribute to
server/client identity, lifecycle checks, diagnostics, or defense in depth, but
they do not replace the existing permission/manifest/policy decision for each
action.

### Increment `GetVersion()` from 1 to 2 and call the rollout additive

Rejected without a compatibility layer. Current v1 drivers require exact version
1 and would lose even read-only discovery when presented with version 2.

### Use title, app-id, or geometry matching

Rejected for target identity. These values are not unique stable target
identities and may change or collide.

### `wmctrl` / `xdotool`

Rejected for native KWin/Wayland target delivery. These X11-oriented mechanisms
do not establish a native Wayland target-bound input contract.

### Enable the existing adapter by setting `available() = true`

Rejected while the mutation body remains global/focus-bound or Driver admission
and transport ownership are unproven. Capability reporting must derive from the
actual accepted contract.

### Focus transaction with read-back after each event

Insufficient without compositor-side target binding. It can detect some races
after the fact but cannot retract an event already delivered to the wrong
surface.

## Compatibility and migration

### Display-server and application compatibility (Wayland-first)

Cua Driver should prefer native compositor-provided capabilities for a **native
KWin/Wayland window** and retain existing X11/Xorg and XWayland routes as
separate compatibility paths for **actual X11 clients**. This RFC does not
remove, deprecate, or replace those backends. Selection must be based on the
trusted live target's display backend and identity, not on a blanket session
assumption, application name, or the mere existence of an X11 socket.

A KWin UUID or helper-issued target token is **never** an X11 window ID. A
native Wayland target must not be reinterpreted as an XID or dispatched through
XTest/X11, XWayland, or desktop-scoped global input if compositor-bound input
is unavailable, refused, partial, or unknown. Refusal cannot authorize a
backend downgrade, a focus-then-global sequence, or replay. Conversely, an
actual XWayland/X11 target may use an existing X11 compatibility route only
when its X11 identity and requested operation are supported, the normal Driver
policy admits that specific route, and that route's documented target and
result guarantees hold. Otherwise it must refuse precisely.

Semantic AT-SPI operations remain a separately admitted option where they
prove the requested target and semantics; they are not a covert substitute for
refused raw input. Explicit user-authorized desktop-scoped input is distinct
from an attempted fallback for a target-scoped operation. Preserve existing
backend-specific limitations and truthful delivery/result metadata.

The original preferred rollout below describes a proposed compatibility
strategy, not the protocol-2 rollout actually merged in #9088. Compatibility
of deployed driver/helper combinations remains an acceptance question.

- old driver + new helper: `GetVersion() == 1` and `GetWindows()` continue to
  work; the old driver ignores optional capabilities/methods;
- new driver + old helper: discovery works, target-input capability is absent,
  and raw KDE input remains refused;
- new driver + new helper: target input is enabled only after capability,
  Driver admission, generation, and target checks pass.

If a wire-incompatible change becomes necessary, the RFC must be updated with a
parallel/dual-version migration before implementation. The design must not
silently trade away existing read-only discovery compatibility.

No unsafe fallback is introduced during rollout. Mismatch, missing capability,
policy denial, or invalid transport/generation before dispatch produces a
precise refusal. Once dispatch may have begun, preserve partial/unknown results
and prohibit replay, including across helper upgrades or rollback.

Rollback is straightforward only if discovery remains separable from mutation:
disable/remove the new mutation capability and the driver returns to the current
read-only KWin posture.

The first user-visible implementation should use a `feat(cua-driver): ...` pull
request title because safe target-addressable KDE raw input is a new capability.

## Security, privacy, and telemetry

The KWin helper runs inside the compositor process and is therefore part of a
privileged desktop trust boundary. Mutating its API is materially more sensitive
than the current read-only snapshot surface.

Required properties:

- verify the D-Bus service owner and expected KWin session process;
- verify same-user/session ownership as server-identity evidence;
- run normal Driver permission/manifest/policy/resource/lifecycle admission for
  every mutation action, including actions using cached compositor connections;
- do not treat D-Bus sender PID, process name/path, token possession, or cached
  transport state as a substitute for that per-action Driver decision;
- follow the accepted trusted-local model: do not claim the transport is a
  sandbox against arbitrary hostile native code running as the desktop account;
- do not trust caller-provided titles, app IDs, geometry, or PID without a fresh
  compositor snapshot;
- bind mutation to an opaque live target plus helper/KWin generation and the
  current admitted operation's private connection identity and sequence;
- invalidate transactions on helper/KWin restart, stale identity, policy/lifecycle
  invalidation, or capability loss without erasing acknowledged progress or
  uncertain delivery;
- reject duplicate/replayed operations and never replay partial/unknown input
  after recovery;
- refuse ambiguous target resolution;
- never send global raw input as a recovery path after target routing is chosen;
- avoid telemetry containing typed text, key sequences, window titles, document
  contents, target application data, credentials, or private transport material.

Permitted telemetry should be limited to capability/policy state, wire/capability
version, structured refusal category, operation class, and coarse timing/error
counters that cannot reconstruct user input.

## Implementation plan

The following is the historical staged plan, retained for review. #9088 has
already merged independently. Further changes should be focused on verified
remaining gaps rather than reimplementing the existing input gate. This RFC
itself changes no production input.

### First increment under review: foreground feasibility on Plasma 6.6

The [6.6.4 proof](3506/plasma-6.6-proof.md) resolved the trusted
token-to-KWin-window bridge and exercised supported scripting activation and
active-window confirmation before a bounded portal/libei key burst. Its forced
post-confirmation takeover delivered A's key pair to B. The source review found
no supported KWin 6.6.4 target-bound input primitive in the documented
scripting, D-Bus, effect/plugin, or EIS interfaces examined. Therefore this
foreground candidate failed target safety; it is not accepted for production.
The retained video covers operations 1–6 only and is not visual evidence of the
operation-11 counterexample. Keep AX actions and exact background refusals
unchanged. Do not mark #3972 or #1982 unblocked, or couple this work to #4034's
separate PipeWire release-build dependency.

The target-bound increments below are deferred design work, not prerequisites
for demonstrating the narrower foreground candidate or authorization to ship it.

### Increment 0: feasibility and transport-ownership spike

Before production routing changes:

- identify the supported KWin API that can bind delivery to an exact target;
- demonstrate a positive target-binding canary with two competing windows;
- define and prototype the Driver-owned mutation transport so every action still
  passes through the common Driver admission path;
- specify replay ownership, operation identity, and acknowledgement/result
  semantics before choosing the mutation interface;
- document the trusted-local same-account threat model, ABI/support constraints,
  lifecycle invalidation, and rollback; and
- return to RFC review if the spike requires private KWin internals, weakens the
  common Driver policy contract, or changes the public security boundary beyond
  this proposal.

No raw KDE input support is advertised from this spike alone.

### Increment 1: compatible capability and target identity contract

- preserve v1 read-only discovery for existing clients;
- add compatible capability negotiation or an explicitly reviewed dual-version
  interface;
- add generation-aware target validation;
- bind mutation transport state to the live helper/target generation;
- add connection-scoped operation sequences, atomic duplicate suppression, and
  bounded replay/result state;
- add the Rust target transaction abstraction;
- add contract/unit tests for stale, duplicate, ambiguous, policy-denied and
  restarted targets.

### Increment 2: pointer/keyboard routing and no-fallback enforcement

- route only proven KDE pointer/keyboard operations through the admitted
  target transaction;
- hard-block transition from selected KWin routing to global libei;
- distinguish zero-dispatch refusal from partial/unknown delivery on target,
  generation, capability, policy/lifecycle, or transport failure;
- verify multi-frame drag/type cancellation, acknowledged progress, and no
  replay across missing acknowledgements and reconnects.

### Increment 3: browser setup and health reporting

- route existing-profile browser setup through the common accepted KWin path;
- distinguish identity-only, policy/transport readiness, and target-input
  capability in doctor/health output;
- add compatibility/version diagnostics.

### Increment 4: live Plasma 6 evidence and documentation

- run the compositor-specific Linux desktop harness on the exact candidate SHA;
- test representative Chromium, Firefox, GTK, Qt and Electron targets where the
  harness supports them;
- prove pointer, keyboard, drag, scroll, target closure, focus takeover,
  policy/lifecycle invalidation, and focus restoration behavior;
- update platform support/roadmap/action-support documentation only to the level
  demonstrated by evidence.

These increments may be separate PRs when that keeps review focused. Each
implementation PR must link this RFC and issue #3506.

## Test and acceptance plan

The [foreground proof matrix](3506/plasma-6.6-proof.md#completed-isolated-664-run)
records the failed historical candidate. The tests below remain the stronger exact-target
acceptance plan; common identity, admission, result, and no-replay requirements
also apply to any accepted foreground implementation.

### Contract and compatibility tests

Cover at least:
- mixed native Wayland and genuine XWayland windows in the same KWin session:
  select routes only from trusted current target type and identity;
- never reinterpret KWin UUIDs/tokens as X11 XIDs, including after a stale
  capture, window recreation, or compositor/helper restart;
- retain authorized X11/Xorg and XWayland compatibility for actual X11 clients,
  while refusing an operation whose target/transport guarantees are insufficient;
- no implicit backend downgrade, XTest/XWayland injection, or focus-then-desktop
  input after a native exact-target refusal, partial, or unknown result;
- independently requested desktop-scoped input remains distinguishable from
  an automatic fallback and cannot cause replay of uncertain target input;

- old-driver/new-helper read-only discovery compatibility;
- new-driver/old-helper read-only discovery and target-input refusal;
- capability negotiation and malformed/unknown capabilities;
- snapshot parsing and duplicate tokens;
- two windows owned by one process;
- minimized/hidden targets where relevant;
- ambiguous AT-SPI correlation;
- stale token after window close;
- helper/KWin generation change;
- duplicate/lower/concurrent operation sequences, sequence exhaustion, and
  duplicate multi-frame messages;
- result-cache eviction without sequence reuse; if cached final results are
  supported, exact operation/payload matching without redispatch;
- browser restart and PID reuse;
- workspace and geometry changes;
- stale screenshot coordinates after target movement or resize, with no
  reinterpretation onto the new geometry;
- capture crop/scale/transform conversion and rejection of non-finite or
  out-of-bounds coordinates without clamping;
- target loss before mutation;
- popup/modal/subsurface routing: prove events remain in the certified target
  surface tree when a popup appears or changes between frames; otherwise refuse
  before dispatch or preserve partial/unknown delivery, with no input to a
  different top-level window;
- unsupported operation capability.

### Policy and transport-ownership tests

Explicitly prove:

- every mutating Driver action is admitted through the normal permission,
  manifest/policy, resource, and lifecycle path, including cached connections;
- a policy-denied action reaches no KWin mutation dispatch;
- stale transport state from a previous helper/KWin generation cannot be replayed;
- reconnect or target re-resolution cannot reset replay protection or turn a
  partial/unknown operation into a fresh automatic attempt;
- capability/transport material is not exposed in logs, health output, or
  telemetry;
- public results preserve acknowledged progress, possible additional delivery,
  and the terminal interruption cause as independent machine-readable facts,
  including parity across Rust, Python, TypeScript, CLI, and MCP;
- standard, bounded, and acknowledged unrestricted modes preserve their existing
  semantics; and
- the test plan does not claim same-user hostile-code isolation beyond the
  accepted trusted-local threat model.

Where the chosen design interacts with sandboxed applications or portal policy,
include a representative isolation/compatibility test supported by the
repository harness.

### Target-safety tests

Explicitly trigger:

- user focus change immediately before delivery;
- focus change between drag frames;
- close target during text typing;
- helper/KWin restart during a transaction;
- target replacement with possible PID reuse;
- another window of the same process becoming active;
- policy/lifecycle invalidation or generation loss during a multi-frame operation.

Also exercise queue/payload limits and long-action cancellation without starving
the compositor event loop; competing connections targeting shared input state;
and owner-scoped cancellation that leaves another runtime unaffected. Trigger
lock/unlock and DPMS off/on entirely between dispatch steps, session and keymap
changes, and owner disconnect with held input. Prove old transactions remain
invalid after recovery; held synthetic key/button state is cleared without a
release reaching a replacement or unrelated surface; and cleanup never targets
a replacement window. Record stop latency for each supported public transport
rather than inferring it from
the helper's cancellation acknowledgement.

For every unsafe case, acceptance requires:

```text
structured refusal only if zero dispatch is known; otherwise partial/unknown
acknowledged progress and uncertain remainder preserved
no event delivered to a non-target window
no fallback global input sent
no replay of the operation or its remaining frames
```

A successful driver response alone is not evidence.

Proposed headless orchestration acceptance tests must inspect synthetic tool-call
traces and results without injecting desktop input. Cover an exact-target
zero-dispatch refusal with no automatic desktop-scoped retry; successful
activation followed by target-input refusal, preserving the activation side
effect; a focus change between activation and a requested input; and
partial/unknown delivery without a zero-delivery claim or replay. Distinguish
an explicitly user-requested desktop-scoped operation from a fallback that
reconstructs a target-scoped request. These are proposed tests, not evidence
that current SDK or agent orchestration already enforces the rule.

### At-most-once transport and acknowledgement tests

Use fault injection with independent fixture-owned event counts and adapter
dispatch traces; a returned error alone cannot prove absence of replay.

| Fault / sequence                                                        | Required evidence                                                                                                                                                                                                                                                                                                                                  |
| ----------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Lost final reply after one irreversible event                           | Admit and deliver one click/key event, then suppress the final helper reply. Reconnect and re-resolve the same target. The Driver reports unknown/partial, retains any acknowledged count, and emits no second event. Submit a genuinely new action with a fresh operation identity after new observation and admission; it proceeds exactly once. |
| Disconnect or helper death after a multi-frame progress acknowledgement | Deliver and acknowledge a prefix, allow the next frame to dispatch, then lose its reply. Preserve the acknowledged frames/chars and an unknown remainder, not `target_identity_stale` or a claimed zero remainder. Reconnect/restart does not resend the prefix or resume the suffix.                                                              |
| Duplicate request while active or after completion                      | Repeat the same sequence, including concurrently and after target re-resolution or result-cache eviction. No additional input is emitted; return a replay refusal for that attempt, or a proven cached original final result. Lower sequences and old-connection identities also cannot mutate.                                                    |
| Definitive pre-dispatch failure                                         | Deny policy, invalidate the target, or reject capability before any dispatch; independently prove zero input and a structured refusal.                                                                                                                                                                                                             |
| Known stop after a delivered prefix                                     | A final stop acknowledgement establishes the exact dispatched count and undelivered remainder; preserve a partial result and do not replay it.                                                                                                                                                                                                     |

Run the lost-reply case for pointer and keyboard operations and the multi-frame
case for drag and typing where those capabilities are proposed. Cover the same
result/no-retry behavior through the affected shared Driver, SDK, CLI, MCP, and
browser setup paths. These are implementation acceptance requirements, not
claims of live validation supplied by this documentation-only RFC.

### Live Plasma 6 evidence

At minimum, prove one exact target receives pointer and keyboard input while a
sentinel/second window proves no leaked input. The positive canary must also
show that deliberately selecting the second target changes only the second
target; this demonstrates target addressability rather than coincidental focus.

Expand the stable candidate matrix to representative Chromium/Chrome, Firefox,
GTK, Qt, Electron, two-window, covered, and alternate-workspace scenarios as
supported by the harness. Evidence must observe fixture-owned state and relevant
focus/z-order/no-leak/policy and generation oracles. Focus restoration after
bounded foreground operations must be verified when activation is part of the
accepted implementation.

The expensive desktop matrix should run only after the implementation is stable,
consistent with repository agent guidance, and must record the exact candidate
SHA.

## Related work

- #7070 is astrovm's original KWin-side per-event input gate contribution;
  #9088 incorporated it into upstream on 2026-12-02. #8400 documents open
  findings that should be checked against current code. This RFC neither
  incorporates the implementation into its own diff nor certifies it.
- #7683 separately corrects the `bring_to_front` tool description; it does not
  change input routing or the X11/XWayland compatibility backends.
- #3336 provides the trusted KWin identity adapter used by the proof.
- #7054 was closed as completed after #9088; #3972 and #1982 remain open at
  the 2026-12-13 review. The historical proof did not resolve those reports.
- #4034 tracks KDE recording separately; its release-build PipeWire dependency
  is not resolved by this RFC or a foreground input demonstration.
- #2283 tracks exact existing-profile browser setup across Wayland compositors.
- #2194 tracks trustworthy Wayland cursor-preservation evidence.

These are related constraints/evidence streams, not substitutes for this RFC's
policy-path and exact-target decision.

## Unresolved questions

- **Resolved negatively for the tested foreground candidate:** the Plasma/KWin
  6.6.4 experiment activated and confirmed the exact trusted-adapter-selected
  window through supported scripting APIs, but operation 11 redirected the
  following global portal/libei key pair to B after a forced focus takeover.
  Activation plus confirmation is therefore insufficient for target safety.
  The retained video covers operations 1–6 only; operation 11 is evidenced by
  the machine-readable journal, not video.
- **Resolved for the tested supported interfaces, not universally:** the
  [source/API disposition](3506/plasma-6.6-proof.md#kwin-664-apisource-disposition)
  found no delivery-time target-binding primitive in KWin 6.6.4 scripting,
  D-Bus, effects/plugin, or EIS interfaces examined. Private input internals are
  not treated as supported public APIs.
- What upstream KWin API or separately reviewable supported compositor
  extension could bind each input event to the exact live target/surface tree
  while preserving Driver per-action admission?
- Which mutation transport/interface best preserves per-action Driver policy
  while avoiding an ambient architectural bypass: compatible methods on the v1
  discovery surface, a parallel D-Bus interface/path, or another Driver-owned
  channel?
- If a future supported KWin API offers target binding, can EIS/libei use it
  without retaining focus-global semantics, or is a different transport
  required?
- Should compatible capability negotiation stay on wire version 1, or should a
  parallel interface/path carry a future incompatible major version?
- What exact generation source most reliably prevents stale target tokens and
  mutation transport state across helper/KWin/browser restarts?
- Should the mutation API expose a bounded transaction or atomic operation calls
  so partial multi-frame delivery and cancellation semantics are unambiguous?
  How will the selected transport represent private connection identity,
  increasing sequences, acknowledgement boundaries, and bounded duplicate
  suppression while preserving section 5's mandatory no-replay invariant?
- Can target-bound delivery preserve user foreground posture without activating
  the target, or is bounded activation/restoration required for some event
  classes?
- Which refusal/error names best align with the current typed Driver error
  contract and common policy-denial results?
- Which minimum live application matrix is required before documentation may
  advance KDE from experimental identity support to target-input support?

## Decision record

On 2026-09-29, the maintainer [recorded conditional direction](https://github.com/trycua/cua/issues/3506#issuecomment-5896356295):
the safety/no-replay contract is agreed in principle, but the RFC stays in
`review` pending a live Plasma 6.6 foreground proof with a recording and exact
API calls on #3507. That proof is now complete on Plasma/KWin 6.6.4; operation
11 redirected A's intended key pair to B after confirmation. The guarded
portal/libei candidate therefore failed, and the conditional acceptance did
not trigger. The RFC remains `review` pending maintainer disposition. AX actions
and exact background refusals stay as they are; target-addressable background
input remains out of scope until a supported primitive exists. #4034 remains a
separate decision.

The historical experiment did not establish a safe focus-guarded global-input
primitive. On 2026-12-02, #9088 independently merged protocol-2 gated foreground
input, superseding the pre-merge production-disabled baseline, not the negative
experimental result. This update records that change and the remaining review
scope; it is not a new acceptance decision or runtime certification. The
shared-policy and trusted-local baseline from #3550/#3551 continues to apply.
The requested disposition in #3506 is now whether to retain this contract or
track its remaining acceptance requirements in focused follow-ups, including
ownership, lifecycle, replay and no-global-fallback behavior.
