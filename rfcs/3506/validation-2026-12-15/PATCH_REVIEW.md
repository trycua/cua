# PR #108222 : independent verdict

**Useful validated recovery improvement; HOLD unconditional safety/merge acceptance at tested head.** This is review, not a production fix or upstream approval.

Exact unmerged PR head `c917a87fe6d8b11ef2678f9c83775747990e0d3d`; base `4c286ae7a0dcb86e70a7ad8c23c0f05c89e33ec3`. See source-review/REPORT.md and frozen API metadata for source anchors and raw evidence.

MCP 2.3.0 exposes both `exc.error.code` and `exc.code` (a property). The patch's extraction is correct for that SDK. Narrow classifier matches genuine CONNECTION_CLOSED, not unrelated codes. All 15 upstream-added selected regressions: base 4 PASS/11 FAIL; head15 PASS. Independent25 safety cases: base7 PASS/18 FAIL; head22 PASS/3 FAIL. Tests use identical selections on clean trees, not full canonical suite.

Residual findings:
1. Importing session module before optional MCP installation caches `_McpError=None`; later genuine errors remain unrecognized. Independently reproduced source-level first-run blocker.
2. Recovery failure after confirmed mutation leaks setup RuntimeError instead of structured uncertainty. Reproduced both source and KWin runtime, with one physical mutation/no replay.
3. Pre-existing daemon-proxy message heuristic can steer unrelated protocol errors to CLI fallback. Fail-fast test blocked actual fallback; not evidence of global input delivery.

Repeated read loss is bounded to initial plus one retry, but its second error propagates. Rejected session-label recovery and current-main rebase integration remain outstanding. Coordinate #127219 rather than duplicate existing work. Successful recovery at tested head does not resolve these concerns.

Model: gpt-6.1-sol/openai-codex; reasoning effort unavailable. Preferred GPT-6.2 not exposed through current delegation. No production/remote mutations.
