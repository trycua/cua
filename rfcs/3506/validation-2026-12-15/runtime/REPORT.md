# Linux/KWin PR #108222 runtime validation

## Outcome

Executed **36/36 primary fresh-container trials**, exactly three per base/head × timeout/terminate/nofault × a/wxy cell. Every primary trial completed its observation assertions. Against the desired communication/recovery contract: **base 12 PASS / 6 FAIL; head 18 PASS**. The six baseline failures are intentional observations of the unpatched termination bug, not hidden harness errors.

Executed eight additional trials: four PASS, two FAIL, two INCONCLUSIVE. **Important remaining defect:** when head's session recreation fails after a receiver-confirmed mutation, one physical mutation occurs, no mutation replay occurs, but the caller receives a generic setup `RuntimeError` rather than `transport_outcome_unknown`. Successful-recovery improvements do not resolve failure-of-recovery uncertainty reporting.

No production installation, desktop, packages, source repositories, credentials or configuration were changed. No commits/push/comments/skills edits. All new writes belong to this `runtime/` directory. Actual inherited model: `gpt-6.1-sol`, provider `openai-codex`; reasoning effort unavailable, not preferred GPT-6.2.

## Provenance and recovery of unavailable inputs

The originally supplied scratch investigation and Hermes clone did not exist at first read. The cause is unknown; the full original 2,511-entry evidence collection is unavailable in this turn. It was not preserved by this work. Recovered **174 public files** from `netbospl/cua@0759abe48ec1352a18e2a78f0970b498de452572`, under `rfcs/3506/validation-2026-12-14/`, into `recovered/`. Its public read-only verifier passed: 170 selected source files, 15 release cases, 18 historical transport trials. Historical logs are not counted as new runtime results.

Fresh public API reads confirmed PR open, unmerged, head `c917a87fe6d8b11ef2678f9c83775747990e0d3d`, base `4c286ae7a0dcb86e70a7ad8c23c0f05c89e33ec3`. See `pr-refresh.json`. Private isolated Git worktrees under `inputs/base` and `inputs/head` were verified before every run and stayed clean.

Helper source pin: `35a52b1cc816f6b4f227ada223587ea7f91a4c53`. Runs mounted API-recovered pinned helper source read-only; afterwards an independent Git fetch/worktree verified exact byte equality for all recovered helper files (`INPUT_VERIFICATION.json`). The run source was not originally a Git worktree; this distinction is retained rather than retroactively claiming otherwise.

Recovered official release `cua-driver-v0.75.5-nightly.20261213.49066520022`, archive SHA-256 `0cf85490cb2f7f4471fc20c6d5996e6a958d0d483974303e73c68ebf3206a2d2`; published binary SHA-256 `f7f11e99f6b9a0bdae3f4485449128426229197698e772ac7801f7afbfb87632`. Checked binary before every host launch, inside each container at runtime entry, and immediately before every MCP Driver spawn. Binary was mounted read-only. CLI helper-enablement verbs use this same read-only binary; the runtime-entry check precedes their execution, not a separate immediate check for each CLI verb.

Existing private Podman image survived: immutable ID `sha256:cc3ae74c8c4ee51050faf4842899bafee7533baf3ce64e83e97fb24843062b0d`. Docker daemon was unavailable; rootless Podman worked. Runtime KWin 6.6.7, Python 3.14.4; MCP 2.3.0 and AnyIO 4.15.1. Read-only newly resolved dependency target `deps/`, version inventory in every `versions.json`, byte inventory `DEPENDENCY_MANIFEST.json`. Dependencies differ from unavailable historical environment, but were identical across the primary comparison. They are not claimed to reproduce a full Hermes lock environment.

## Primary results

| Scenario | Base (6 trials each) | Head (6 trials each) |
|---|---|---|
| Timeout after full receiver mutation | `timeout_outcome_unknown`; next read succeeds after recreation | Same; preserved |
| Termination after full receiver mutation | `MCPError: Connection closed`; next read also fails, explicit caller stop/start needed | `transport_outcome_unknown`; automatic recreation and next read succeeds |
| No fault | Actual Driver response; next read succeeds | Same |

All 36: initial target A becomes `a`/`wxy`, sentinel B stays empty; exactly one physical `type_text` request before the read. Explicit separately labelled manual resubmission creates `aa`/`wxywxy`, for two physical mutations per trial. **72 primary physical mutations; zero automatic mutation replays observed.** The manual resubmission is deliberately new user action, not a retry or native operation-ID deduplication test.

The generic `CuaDriverBackend.call_tool`, actual session/bridge/recovery, real MCP SDK, published Driver, actual KWin/helper, and independent GTK fields ran. Binary selection, MCP command selection, and child environment are the only patched invocation seams. PM acquisition/full `Backend.start` preparation is skipped; real `session.start()` and `start_session` run. No mocked SDK, recovery, result shaping, or tool calls. The older published harness used configuration seams that no longer exist at the fresh base/head, so this harness was adapted to the actual current lifecycle.

## Additional results

| Trial, one per revision | Base | Head |
|---|---|---|
| Termination during replay-safe `list_windows` | FAIL: MCPError | PASS: reconnect, retry once, actual read result |
| Two consecutive read terminations | INCONCLUSIVE for repeated-loss coverage: only first response reached | PASS: exactly two interrupted reads/two connections, final MCPError; no unbounded retry |
| Recreation spawn failure after confirmed mutation | INCONCLUSIVE: baseline classifier never reaches recreation | FAIL uncertainty classification: setup RuntimeError; still one physical mutation, zero replay |
| Genuine unrelated Driver tool refusal | PASS: permission_denied, next read succeeds, one connection | PASS: same, no recreation |

The unrelated-error experiment requested a nonexistent tool in standard mode and observed a genuine Driver logical `permission_denied` refusal. It is **not** proof about every unrelated MCP protocol exception; classifier unit tests belong to the separate source-review worker. Recovery failure is injected by the proxy refusing the next spawn (exit 71) after checksum validation, not by modifying Hermes' recovery implementation. Neither baseline additional INCONCLUSIVE case should be sold as a completed recovery-failure/repeated-loss check.

## Receiver completion and settlement

`receiver.jsonl` captures per-target monotonically ordered `changed`, `key-pressed`, `key-released` events with `monotonic_ns`, keyval/keycode and integer modifiers. The key controller runs in capture phase. Field-state JSON is written atomically and carries its own observation timestamp. One shared file may interleave two receiver processes; analysis checks monotonic order per receiver, not a fictional total causality ordering across applications.

Each recorded caller operation includes invocation start, caller return or exception boundary, state immediately after return, and a **0.4-second settlement interval**, with after-settlement timestamp/state. Analysis records first field-completion timestamp separately. Proxy logs real Driver responses and a response-suppression timestamp before termination/timeout delivery loss; this marks fault initiation, not an exact kernel pipe-close timestamp. The caller's exception time is its return boundary, not the moment of transport close.

For all 24 primary fault trials receiver completion precedes suppression and caller return. In **6/12 no-fault controls**, the observed full field completion occurred *after* caller return (roughly 53–65 ms later), yet before settlement. This is an observed asynchronous completion distinction, not an assertion failure to hide: the first analysis attempt wrongly asserted completion-before-return for controls, failed, and was corrected to report the measured ordering (`analysis.stderr` preserves that failure). The independent receiver is not native Cua acknowledgement.

All primary key transitions recorded in these trials reached A, not B; B text remained empty. This does not contradict the historical cross-focus release experiment: the new runtime matrix does not move focus between press/release. No general isolation or stuck-key guarantee follows.

## Fallback boundary

Every primary physical input request retained explicit pid, window_id and `delivery_mode=foreground`. Recovery issued no additional mutation request and no weaker untargeted request. Actual Driver responses label the libei route **`global_input`**, including no-fault baseline controls. Therefore this route name is not evidence that Hermes recovery silently selected fallback, and these results must **not** be described as proving global-input-free delivery. They show no recovery-induced alternate mutation request at the observed transport boundary; full backend/agent-loop fallback acceptance remains outstanding.

## Attempts, limitations, reproduction

Two prerequisite runs are retained separately: first failed before MCP spawn due to missing `ruamel.yaml` import (hidden until lifecycle import probe); installed only into dedicated `runtime/deps`, never production. Second no-fault prerequisite succeeded and made two explicitly labelled mutations; it is not counted among primary 36. Eight additional trials made two mutations total (one per recovery-failure trial). Overall raw evidence contains **76 physical mutations**, including prerequisites, not just primary 72. There was no automatic action retry. A failing analysis was rerun read-only after fixing its invalid control assumption, not after resubmitting input.

Run `python3 verify.py` for read-only manifest, coverage, timing, mutation counts, and output-integrity checks. `python3 analyze.py` rebuilds result summaries from raw evidence. `python3 run.py base|head timeout|terminate|nofault a|wxy REP UNIQUE_ATTEMPT` launches one new disposable session; never reuse run names. `matrix.py` launches 36 sessions with two isolated containers in parallel and refuses existing directories. Do not rerun it over retained evidence. Only containers have network disabled; public source/package recovery on host used network without production credentials. No host D-Bus/display/input sockets or devices are mounted. Every runtime container is removed; final `podman ps` was empty.

Not exercised: full LLM/tool-handler/approval loops, native persistent deduplication, partial-prefix interruption, process/agent restart durability, canonical installed Plasma VM qualification, every replay-safe tool, every modifier/keymap, and native receiver-ACK protocol. This worker does not claim independent final review. Parent should inspect raw logs, integrate source-review tests, and preserve the residual recreation-failure defect in the upstream recommendation.
