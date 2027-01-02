# PR #108222 independent source review

## Verdict

**Useful narrow fix, not unconditional acceptance.** With MCP already importable, exact PR head passes every added upstream regression and improves deterministic read recovery and mutation uncertainty reporting. Three independent safety-contract failures remain: first-run optional-dependency import caching, loss of structured mutation uncertainty when recreation itself fails, and a pre-existing string-based transient-error branch that can route unrelated protocol errors to CLI fallback. No production fix was edited.

This is Phase A/source-level evidence, not the 36-scenario Linux/KWin runtime experiment. No receiver, desktop input, production Hermes process, credential, production configuration, or native driver was used here.

## Exact sources and evidence

Fresh GitHub API metadata in `pr.json` reports PR **open, unmerged**, head `c917a87fe6d8b11ef2678f9c83775747990e0d3d`, base `4c286ae7a0dcb86e70a7ad8c23c0f05c89e33ec3`. Remote `refs/pull/108222/head` also matched. `upstream.diff` is the exact base-to-head diff. Discussion and issue #108215 are preserved in `pr-comments.json`, `pr-reviews.json`, `pr-review-comments.json`, `bug.json`, and `bug-comments.json`. Retrieval time, source-file checksums and clean worktree states are in `METADATA.json`.

The supplied old scratch directory did not exist on this execution host. Only selected published historical context was recovered from netbospl/cua commit `0759abe48ec1352a18e2a78f0970b498de452572` under `historical/rfcs/3506/validation-2026-12-14/` (HANDOFF, README, PROVENANCE, original release checksum list). `historical-tree.json` records the published tree. This is **not** the complete original investigation. The historical checksum list contains original-source entries and is not a verification manifest of our selected recovered subset; published transformations are mapped by PROVENANCE.

Actual model: **gpt-6.1-sol / openai-codex**; reasoning effort unavailable. No GPT-6.2 substitution is claimed.

## Executed comparison

| Identical test selection | Unpatched base | Patched head |
|---|---:|---:|
| All 15 regression cases added by PR | 11 FAIL / 4 PASS | 15 PASS |
| 25 independent focused safety contracts | 18 FAIL / 7 PASS | 3 FAIL / 22 PASS |

Counts and per-case PASS/FAIL classifications are machine-derived in `RESULTS.json`; complete pytest output, JSON reports, exact bwrap commands and stderr are under `runs/upstream-added-{base,head}/` and `runs/independent-{base,head}/`. Failed assertions were retained, not converted to xfails. Base failures are expected differential evidence, not a claim that all contracts newly regress on head.

Upstream tests are byte-for-byte head copies of the four changed/added regression files, applied externally against each clean source tree. Selection includes two daemon tests, two classifier/retry tests, three real-stdio crash cases and eight memory-peer cases. These run direct pytest with `-c /dev/null --confcutdir=/suite` rather than the repository's canonical whole-suite runner/conftest. Every selected upstream case needs only its file-local fixtures. An initial wider 39-case attempt had 38 passes and one missing shared fixture (`grant_computer_use_approvals`); that is preserved in `runs/upstream-head-attempt2`, not represented as a clean full-suite result. Initial missing ruamel dependency collection failure is preserved as attempt1. Platform-marker and asyncio fixture-default warnings remain in logs.

All executions used Python 3.14.10, MCP and mcp-types 2.3.0, AnyIO 4.16.0, pytest 9.2.0. The same venv serves both trees. Complete dependency versions are in `requirements.freeze.txt` and `SDK_PROBE.json`; install output is retained. This is a freshly built focused-test environment, **not** a repo-lock/previous-image environment. Docker API was unavailable on this host; no surviving daemon image was used.

## Actual SDK representation: PASS

`SDK_PROBE.json`, `sdk_probe.py`, and `runs/sdk-probe/` preserve executable introspection of the sandbox SDK. `installed-sdk-probe.json` independently introspects the already installed dependency without launching/configuring Hermes.

MCP 2.3.0 has `MCPError.error = ErrorData(...)`, and **also exposes `MCPError.code` as a property returning `self.error.code`**. Both equal `CONNECTION_CLOSED == -32000`. Therefore the PR's `getattr(exc, "code", None)` is correct for this actual SDK; rejecting it merely because the data are nested would be wrong. The full class/property source and exception-module SHA-256 are recorded. Genuine SDK EOF tests use the real dispatcher; they prove the classifier works for real generated exceptions, not only manually constructed stand-ins. No claim is made for every older MCP version or a different class exposing only `error.code`.

## Source and safety analysis

### 1. Narrow classifier and successful recovery: PASS with preloaded SDK

Head `cua_backend_session.py:23-38,403-409` imports the SDK class and constant, checks `isinstance(MCPError)` and exact code, not English closure text. Localized closure matches; unrelated INVALID_PARAMS/internal errors whose messages say `Connection closed`, and ordinary RuntimeError, remain outside this classifier.

`_recreate_session` (429-453) tears down under the lock, clears capabilities/schema/version, calls embedded-daemon `ensure_alive()` before rebuilding the proxy lifecycle, and redeclares the remembered public label. `ensure_alive()` restarts only an exited private process, not a live one. Added daemon tests verify stop → daemon → start ordering. The real SDK memory/stdio tests verify transport-reset notification, public-label redeclaration, replacement reuse and successful later reads when redeclaration is accepted.

`_TRANSPORT_REPLAY_SAFE_TOOLS` is unchanged: `get_cursor_position`, `get_displays`, `get_screen_size`, `get_window_state`, `list_apps`, `list_windows`. All six retry exactly once in the focused test; mutation and unknown-tool names stay outside the allowlist. This does not establish that every read has zero file-side effects (for example screenshot output); it establishes the existing whitelist decision and input-mutation non-replay boundary.

### 2. Import-time cached missing dependency: FAIL (merge blocker)

`test_sdk_installed_after_module_import_is_recognized` deterministically loads the unchanged module while only MCP imports are unavailable, restores normal import availability, and invokes the classifier on a genuine installed MCPError. It still returns false on head because `_McpError` remains `None`.

This independently reproduces the concern in kvnloo's December 15 comment. It also applies at this exact head: `cua_backend.py:30` imports the session module before `ensure_import("computer-use")` at 279. Installing an optional dependency later does not refresh that cached global. No real installation or production module replacement was needed for the reproduction. Recommendation: resolve the optional SDK class/constant at classification time or use an explicitly refreshed cache, and retain the lazy-install regression when rebasing. No fix implemented here.

### 3. Recreation failure loses structured mutation uncertainty: FAIL, no replay observed

Head `call_tool:521` recreates **before** returning `_outcome_unknown` at 523. If recreation/daemon restart/initialization/redeclaration raises, that secondary exception escapes instead of `transport_outcome_unknown` / `fresh_state` for the original potentially delivered mutation.

`test_failed_recreation_never_replays` passes for read and mutation: one `_call_tool_async` invocation and one recreation attempt, no CLI path. `test_failed_recreation_preserves_mutation_uncertainty` fails with `RuntimeError: synthetic recreation failed`. This is a pre-existing recovery-path limitation newly reached for MCPError by this PR, not an assertion that the patch adds automatic replay. Recommendation: preserve original action uncertainty in the returned error even if recovery fails, separately reporting recovery failure.

### 4. Repeated loss and bounds: PASS for the asserted bounds, limited error handling

A replay-safe read that loses both first and replacement connections performs two calls and one recreation, then propagates the second MCPError. There is no infinite retry. Separate explicit mutation calls each perform one call only. The second read retry at `call_tool:524` is outside the original try/except, so its failure is not reclassified/normalized by that block. This bounded propagation is recorded, not called successful recovery.

### 5. Unrelated protocol error with transient-looking text: FAIL, pre-existing branch

Ordinary unrelated MCP errors propagate unchanged with no reconnect or CLI attempt (six focused cases pass). However `_is_transient_daemon_error` (412-418) matches phrases such as `daemon proxy` in **any exception**, and `call_tool:512-518` checks this before the new narrow closed classifier. `MCPError(-32602, "daemon proxy invalid parameter")` therefore attempts CLI fallback for a read rather than propagating the protocol error. `test_unrelated_mcp_error_daemon_proxy_text_must_not_trigger_cli_fallback` fails on both base and head.

The test replaces `_call_tool_via_cli` with a fail-fast mock, so no subprocess or input fallback actually executes. This establishes an unintended CLI transport decision, **not observed global-input delivery**. Recommendation: distinguish genuine transport/transient errors from protocol/tool errors before using message heuristics. The new classifier itself remains narrow; the whole call_tool policy does not universally reject unrelated errors.

### 6. Timeout recovery and mutation safety: PASS within source-level scope

The focused timeout regression observes one mutation attempt, `timeout_outcome_unknown`, suspect state set, no immediate replay, and recreation before a following read. Successful closed-transport recovery returns `transport_outcome_unknown` / `fresh_state` without replaying click, type_text, key_press, run_steps, or an unknown future tool. Upstream real-stdio journals and memory-peer logs independently count the MCP requests reaching synthetic peers. Local focused tests count async-call invocations only; they are not physical desktop mutation counts. No global-input fallback is entered on successful normal closed-error paths in these tests.

### 7. Rejected public labels and current-main integration: outstanding

`_redeclare_session` returns false for a driver refusal, but `_recreate_session` ignores it. Both discussions identify `session_unavailable` after refused old-label reuse and related PR #127219. The added upstream peers always accept declaration, so their green recovery results do not validate rejected-label recovery or a live Driver/KWin session.

The latest PR discussion also warns of current-main rebase conflict involving removed `_capability_version`. This review tests exactly the declared PR head/base; it does not claim a current-main merge/rebase was exercised. Coordinate rebasing and existing label-recovery work upstream; do not open a duplicate production fix from this investigation.

## Isolation and reproducibility

`bwrap --unshare-all` disables networking and isolates PID/IPC/etc. Only `/usr`, synthetic `/dev`/`/proc`, read-only venv/source/test trees and one writable per-run output are mounted. HOME/HERMES_HOME are synthetic; production `<LOCAL_PATH>`, D-Bus, X11, Wayland sockets and credentials are absent. Environment is cleared before the test interpreter starts. The stdio crash fixture can launch only its synthetic Python peer in this namespace; memory-peer fixtures forbid native Popen. The existing source worktrees remain clean.

Re-run without overwriting any evidence:

```sh
cd <LOCAL_PATH>
python3 run_review.py upstream-added-base rerun-upstream-base
python3 run_review.py upstream-added-head rerun-upstream-head
python3 run_review.py independent-base rerun-independent-base
python3 run_review.py independent-head rerun-independent-head
```

Failure exit status is expected for base and independent safety findings. The runner records exact commands/stdout/stderr/JSON in a new runs directory and refuses existing destinations. Rebuild the local venv if needed with `uv venv venv; uv pip install --python venv/bin/python -r requirements.freeze.txt` (dependency downloads are remote reads; tests themselves remain offline). `repo`, `base`, `head`, `venv` are disposable supporting state and excluded from the compact evidence manifest. `source-review/EVIDENCE_MANIFEST.sha256` covers reports/scripts/test copies/raw metadata/results/logs and selected recovered historical context, not those bulk trees.

No commits, pushes, comments, PR edits, skill edits, production fixes or production launches were performed. Runtime acceptance, physical mutation-send counts, receiver settlement and KWin recipient-isolation remain the runtime worker's separate responsibility.
