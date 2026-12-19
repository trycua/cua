# KWin safety investigation: bounded evidence, 2026-12-14

This supplements RFC #3507 as an acceptance contract, not a competing backend or
production change. Original artifacts remain preserved locally. The selection
contains receiver events, wire/results, version records and reproduction sources;
it excludes binaries, caches, build trees, configuration homes and redundant logs.
Run `python3 verify.py` here for read-only evidence verification.

## Findings and boundary

- Five independent disposable KWin sessions: **10/10 focus-transfer cases**
  delivered the paired release to B after press on A; **5/5 same-focus controls**
  released on A. No release-induced B text mutation or stuck Shift was observed.
  This is direct Python/libei → source-built helper → KWin → GTK, **not
  Driver-generated paired-release delivery**. Intentional modifier cleanup and
  strict event isolation are separate requirements. Helper passed/dropped counters
  did not count these accepted releases and cannot certify transition isolation.
- **12 fault trials plus 6 matched controls**, three per timeout/terminate × a/wxy
  cell and three controls per payload. Actual pinned Hermes generic
  `CuaDriverBackend.call_tool`, session/bridge, MCP SDK, unchanged published Driver,
  KWin/helper and GTK were exercised. No typed convenience call, tool-handler,
  approval or LLM-agent decision loop was exercised.
- Timeout after independent confirmation of full field mutation returned
  `timeout_outcome_unknown`. The next `list_windows` read recreated transport,
  without automatic mutation replay. This read tests connection freshness, not
  accessibility field readback; GTK logs independently establish field contents.
- All six terminated-transport trials raised `MCPError: Connection closed`; the
  next read also failed until explicit caller stop/start. This MCP 2.3.0 recovery
  and result-shaping gap is distinct from replay. Zero automatic mutation replay
  was observed in these finite trials. Deliberate manual resubmission produced
  `aa` or `wxywxy`; it is not native same-ID deduplication testing.

The proxy forwards genuine MCP traffic, waits for genuine Driver response plus
independent receiver mutation, then suppresses the response. It does not create a
receiver ACK protocol. No partial-prefix transport interruption was tested.

## Pinned inputs and provenance

| Input | Exact tested value |
| --- | --- |
| Cua helper source / actual current upstream main at fresh read | `35a52b1cc816f6b4f227ada223587ea7f91a4c53` |
| Hermes source | `2d3650fb62ff8a76ae5e222f5ebae809c18e299f` |
| Driver release | `0.75.5-nightly.20261213.49066520022`, Linux x86-64 |
| Driver binary SHA-256 | `f7f11e99f6b9a0bdae3f4485449128426229197698e772ac7801f7afbfb87632` |
| Release archive SHA-256 | `0cf85490cb2f7f4471fc20c6d5996e6a958d0d483974303e73c68ebf3206a2d2` |
| Container runtime | KWin 6.6.7; Python 3.14.4; MCP 2.3.0; AnyIO 4.15.1 |
| Release receiver dependencies | libei 1.5.0-3; GTK 4.22.4+ds-0ubuntu0.2 |
| Retrospective image ID | `cc3ae74c8c4ee51050faf4842899bafee7533baf3ce64e83e97fb24843062b0d` |

Transport image/source cleanliness observations are retrospective, **not immutable
per-run attestations**; the original launcher used an image tag. Published Driver
hashes were checked before each run and each MCP spawn. These software-rendered
container sessions are not full Plasma VM qualification.

[PROVENANCE.json](PROVENANCE.json) maps original relative path and original hash to
published path and sanitized hash. Local root/dependency paths were redacted;
launchers now require explicit portable inputs and validate run names. Source
manifests describe original bytes, not transformed bytes. Original transport
manifest verification checked 2,511 files before selection. Historical failed
prerequisite/session-only trials are excluded, not counted as successful fault
trials. Earlier protocol-free 6.6.4/6.6.6 experiments remain historical negative
results for different paths, not counterexamples to the merged gate.

## Current compliance / remaining acceptance

| Requirement | Classification | Evidence / outstanding work |
| --- | --- | --- |
| Protocol-2 gate, common foreground delivery, no-helper/background refusal | Implemented and runtime-verified for covered paths | Existing four published-binary suite runs reported 14/14 gate and 8/8 Driver; original full logs remain local, not republished here. |
| Every key transition remains on exact target | Experimentally demonstrated limitation | 10 paired releases reached B at direct helper boundary; Driver-generated seam outstanding. Preserve cleanup without unrelated-window delivery. |
| Live target UUID and disconnect cleanup | Source-confirmed; not fully verified | #9088 supplies lookup/gating/owner-disconnect cleanup; target replacement, generation and adversarial ownership acceptance remain open. |
| Receiver-confirmed prefix / final field contract | Unsupported natively in tested path | Gate counts are events, not application commits. Independent GTK field oracle is not Cua receiver ACK support. |
| Unknown timeout outcome and no automatic mutation replay | Implemented and runtime-verified, scoped client integration | Six timeout trials; not full agent-loop/restart guarantee. |
| Automatic terminated-session recovery | Experimentally demonstrated limitation | Six `MCPError` trials require caller restart. |
| Stable native operation identity, persistent dedup | Unsupported in tested protocol | Ephemeral gate/JSON-RPC IDs are not persistent action identities. Same-ID, reconnect/restart and conflicting-payload cases outstanding. |
| No implicit global fallback across SDK/agent boundaries | Outstanding acceptance requirement | Driver refusal coverage does not certify agent orchestration; explicit desktop intent remains distinct. |
| Native Wayland, XWayland and X11 compatibility | Implemented routes; not fully verified here | New keyboard trials are native Wayland GTK only. Preserve independently admitted XWayland/X11 routes; no weaker global fallback. |
| Popup grabs, Xwayland sharing, pointer releases, IME, lifecycle races | Outstanding acceptance requirements | #8400 source findings need individually scoped regressions; this selection does not establish exploitability or resolution. |
| Canonical E6 Plasma qualification | Outstanding acceptance requirement | #9566 still reports three stable installed-VM runs outstanding. |
| Driver admission / policy parity | Source-confirmed existing boundary; not exhaustively verified | Gate does not replace standard/bounded/unrestricted admission or shared compositor policy. No policy bypass is authorized; cross-surface parity acceptance remains. |
| Capture-bound coordinates, geometry and certified surface tree | Outstanding acceptance requirement | New keyboard evidence cannot qualify click transforms, resize/move races, popup/modal/subsurface identity or non-finite/out-of-range refusal. |
| Owner-scoped cancellation / held-state cleanup | Implemented cleanup observations; not fully verified | Shift cleanup observed after disarm in five sessions; no proof for mid-action cancellation, buttons, target loss or every transition. |
| Bounded queues / payloads / duration and concurrent gestures | Outstanding acceptance requirement | No starvation, resource-limit, cross-connection conflict or scheduling qualification performed. |
| Lock / display-off / session switch / keymap / helper restart invalidation | Outstanding acceptance requirement | Retain generation/authority revocation and unknown-outcome semantics; caller transport restart does not qualify compositor lifecycle races. |

## Reproduce safely

Never run these scripts against a host display. Use a new writable copy of this
bundle for runtime runs; retained run directories intentionally refuse overwrite.
The offline verifier needs only Python 3. Container execution requires Podman,
private source clones at the exact Cua/Hermes pins above, the checksum-verified
Driver binary and the helper test image. No production installation is required.

Use a dedicated reproduction directory with `worktree/` containing pinned Cua,
`hermes-agent/` containing pinned Hermes and
`releases/latest/unpacked/cua-driver` containing the verified binary. Set
`REPRO_ROOT` to that directory. Build the test image from the pinned Cua helper
`tests/` tree using [Containerfile.driverlib](scripts/Containerfile.driverlib)
(the upstream recipe plus runtime `libxtst6`), tagged
`localhost/cua-kwin-target-helper-test-driverlib:latest`. Build/install commands in
session scripts execute **inside disposable containers only**. This is not an
instruction to invoke the helper installer on the host.

For transport, also set `DEPENDENCY_SITE_PACKAGES` to a dedicated read-only
Python-compatible dependency directory providing the tested MCP/AnyIO versions
and pinned Hermes import dependencies. Original runs borrowed existing dependencies
read-only rather than resolving a fresh Hermes lock environment. Do not mount a
production home, credential/config directories or host display/D-Bus/input devices.

```sh
# In a fresh copy with the retained run-* directories moved aside:
bash followup-release/run.sh
# In followup-transport/, with unique new names:
python3 run.py backend-timeout-a-new timeout a
python3 run.py backend-timeout-wxy-new timeout wxy
python3 run.py backend-terminate-a-new terminate a
python3 run.py backend-terminate-wxy-new terminate wxy
python3 run_control.py backend-control-a-new nofault a
python3 run_control.py backend-control-wxy-new nofault wxy
```

Repeat each transport cell three times. The release runner launches five fresh
sessions. Runtime artifacts from these adapted launchers are **new evidence**;
this consolidation verified retained originals and did not repeat desktop input.
`followup-release/analyze.py` reproduces the historical analysis but writes a
summary/manifest; do not run it on frozen publication evidence. Use `verify.py`
for read-only validation instead.

## Attribution and follow-up

The gate came from astrovm's #7070, integrated by #9088; this is not a claim of
authorship. recvlab-bench's independent Qt token model motivated separate confirmed
prefix/final-field recording; its synthetic same-token no-edit result is not Cua
deduplication evidence. riony's #9566 lane remains the canonical real-Plasma work.

Fresh GitHub reads on 2026-12-14: #3507 open at
`a95c6b4a651341d35c1be70e0c14cda4f52ae093`; #9088 merged at
`48e83f3c92e21e418985640b9f6197c306f90d1d`; #8400 and #9566 open;
NousResearch/hermes-agent#74799 closed. The PR's base commit
`eb679b9e021146c5d948e58b8422e6b0589cf3b1` is an older ancestor, **not actual
current main**. Current main matches the tested Cua pin; no superseding helper
change was found. #74799 concerns older timeout poisoning; the observed
closed-connection classifier gap is a separate proposed follow-up, not a claim
that the closed issue remains unfixed. No comments/issues or draft descriptions
were published.

AI assistance: consolidation used `gpt-6.1-sol` via `openai-codex`; reasoning effort
was not exposed. Earlier artifacts disclose `gpt-6-luna` for the original phase
and `gpt-6.1-sol` for follow-ups. Independent final review belongs to the publishing
parent and is not claimed complete by this document. Finite observations are not
universal safety, at-most-once or exactly-once guarantees.
