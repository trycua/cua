# Bounded Hermes recovery comparison : 2026-12-15

Historical frozen execution, not a test of current main or a production fix.
**GO for bounded successful-recovery evidence; HOLD unconditional acceptance.**

| Identical selection | Base | PR head |
| --- | ---: | ---: |
| Linux/KWin runtime | 12/18 | 18/18 |
| Selected upstream regressions | 4/15 | 15/15 |
| Independent focused contracts | 7/25 | 22/25 |

Base `4c286ae7a0dcb86e70a7ad8c23c0f05c89e33ec3`; head
`c917a87fe6d8b11ef2678f9c83775747990e0d3d` (Hermes #108222).
36 fresh-container primary trials, exactly three per revision ×
timeout/terminate/nofault × a/wxy. Successful transport recreation improves
termination recovery without automatic mutation replay; timeout behavior is
preserved. 72 primary physical mutation requests include a separately labelled
manual resubmission per trial, which duplicates text. Eight additional trials
are 4 PASS / 2 FAIL / 2 INCONCLUSIVE; baseline branches not reached are not passes.
Two prerequisite attempts are excluded. Full local archive records 76 physical
mutations including prerequisites; this selected bundle contains 74, not 76.

## Settlement acceptance

In 6/12 no-fault controls, full receiver mutation occurred 53.44–64.51 ms after
caller return, before the experimental 400 ms settlement boundary. Driver
completion is not application receipt. Following @recvlab-bench, qualification
must sample **both target and sentinel at completion and after a declared
settlement interval**, retaining ordered per-receiver key-down/up/edit events,
modifier state, caller outcomes and observation timestamps. Do not invent total
cross-process ordering. A 400 ms interval is an experimental parameter, not a
universal safety guarantee or native receiver ACK. Confirmed prefixes,
partial-prefix interruption and persistent operation-ID deduplication remain
unverified.

The Driver reports `global_input`, including controls. The supported conclusion
is **no observed recovery-induced alternate mutation request**, not a
global-input-free route, strict recipient isolation, or full agent-loop safety.
This matrix did not transfer focus between press and release.

## Residual issues and attribution

- Optional-MCP first-import cache: `_McpError=None` survives later SDK
  availability; source-level reproduction confirms @kvnloo's diagnosis.
- Failed recreation after confirmed mutation: one physical send, no replay,
  but a generic setup RuntimeError replaces structured uncertainty. This is
  a pre-existing recovery-path limitation newly reached by closed-MCP recovery,
  not evidence that #108222 introduced mutation replay.
- Pre-existing transient-message CLI classification: fails on both revisions.
  A fail-fast substitute blocked the CLI; no actual global fallback delivery
  was demonstrated by that test.
- Rejected label recovery and current-main rebase integration remain separate.
  #127219 is closed unmerged; #118979 is open. Search also found open #158203, whose four-line name-plus-English-message
  classifier does not establish strict SDK-code matching; it was statically
  inspected, not executed. Other open classifier proposals
  #117367 and #115064 were inspected, not executed or approved. #132724 is closed
  unmerged. Coordinate existing work instead of opening a competing backend.

Separately, open Hermes #158764 proposes fixes for both import initialization
and failed-recreation uncertainty. A later local investigation exercised its
exact session-source overlay at a22f471797a1f3bd571c1d32a9efdfed932f7503:
both core residual probes passed with the actual English SDK sentinel, while
the additional diagnostic/lifecycle probe lacked `recovery_error`. This was
not a full-tree or KWin validation of that proposal; full checkout acquisition
timed out. The retained comparison below remains historical #108222 evidence,
not a claim that these residual defects have no upstream solution. Coordinate
existing fixes before proposing another implementation.

Thanks @kvnloo for code-path identification, @recvlab-bench for receiver and
settlement methodology, and @riony for canonical KDE qualification (#9566).
This complements Cua #8400/#9566, not canonical installed-Plasma acceptance.
No macOS/Windows runtime validation was performed here.

## Evidence and authority

See [comparison](COMPARISON.md), [review](PATCH_REVIEW.md),
[runtime report](runtime/REPORT.md), [source report](source-review/REPORT.md),
[reproduction](REPRODUCTION_GUIDE.md), [provenance](PROVENANCE.json), and
[upstream read snapshot](UPSTREAM_STATUS.json). Source reports are retained
checkpoint documents: references to local files absent from this deliberately
selected bundle do not imply those originals are published.

The unavailable original historical full archive was not reconstructed. Only
174 files of its previously published sanitized subset were recovered. The new
phase-3 archive is retained locally; all 1,984 entries verified before selection.
PROVENANCE maps selected original bytes to published bytes. Wire copies omit
only initialize/tools-list response bodies; every physical send and tool
response is retained. No screenshots, binaries, dependency trees, personal
paths, credentials or production configuration are included.

The latest read snapshot records Cua RFC head `0759abe48ec1352a18e2a78f0970b498de452572`
and Hermes PR head unchanged at the tested pin. Current-main static inspection
is separate, not fresh execution: Hermes `a704c4376c7670e3e0e06a3baf84696146c8d5cb`
still lacks the MCP classifier and retains the transient-message heuristic;
Cua `65c84a97cd518173aab66e9f4b4189cd1a353f92` retains the release bypass.
Those moving references are retrieval snapshots, not historical runtime pins.

AI-assisted selection/documentation: `gpt-6.1-sol` / `openai-codex`; reasoning
effort unavailable. Preferred GPT-6.2 was not available. This candidate requires
independent review; prior phase-3 review does not approve this publication diff.
